use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::future::{Future, ready};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use betterlite_anthropic::cache_aware_routing::services::MinimumCacheTokens;
use betterlite_anthropic::cache_prediction_targets::plan_counting::ThinkingCacheSupport;
use betterlite_anthropic::cache_prediction_targets::target::WireRequest;
use betterlite_core::routes::CallType;
use betterlite_models::baseline_history::usage::Usage;
use betterlite_models::catalog::{BundledCatalog, ModelCatalog};
use betterlite_models::decisions::Json;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_registration::{
    JsonObject, ModelCostEntries, ModelInfoLookup, ModelRegistry,
};
use betterlite_models::price_lookup::{PriceLookup, PriceRecord, PricedModel};
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::provider_model_sets::ProviderModelSets;
use betterlite_models::resolution::ResolutionContext;
use http::{HeaderMap, HeaderValue};
use secrecy::SecretString;
use serde_json::Number;
use tokio::sync::{Semaphore, watch};
use url::Url;

use crate::deployment_identity::spec::DeploymentSpec;
use crate::routing_baselines::baseline::{Baseline, BaselineResolver};
use crate::routing_baselines::collector::{
    BaselineLog, BaselineRouter, Clock, Collector, CompletionEvent, PreCallRequest, RouteStamp,
    TokenCounter,
};

pub(crate) const MESSAGES_URL: &str = "https://api.anthropic.com/v1/messages";

// The real bundled catalog, so the provider a bare model name resolves to is the shipped one.
pub(crate) struct World {
    pub(crate) catalog: Arc<ModelCatalog>,
    known: BTreeSet<String>,
    custom: BTreeSet<String>,
    environment: BTreeMap<String, String>,
}

impl World {
    pub(crate) fn new() -> Self {
        Self {
            catalog: BundledCatalog::default().get(),
            known: BTreeSet::new(),
            custom: BTreeSet::new(),
            environment: BTreeMap::new(),
        }
    }

    pub(crate) fn resolution(&self) -> ResolutionContext<'_> {
        let registry = JSONProviderRegistry::load();
        ResolutionContext {
            catalog: self.catalog.as_ref(),
            known_model_names: &self.known,
            custom_providers: &self.custom,
            environment: &self.environment,
            registry,
            policies: ProviderPolicies::default(),
            globals: GlobalCredentials::default(),
        }
    }
}

pub(crate) fn object(text: &str) -> JsonObject {
    serde_json::from_str(text).expect("the fixture is a JSON object")
}

pub(crate) fn json(text: &str) -> Json {
    serde_json::from_str(text).expect("the fixture is JSON")
}

pub(crate) fn spec(model_name: &str, params: &str, info: &str) -> DeploymentSpec {
    DeploymentSpec {
        model_name: model_name.to_owned(),
        litellm_params: object(params),
        model_info: object(info),
        extra: JsonObject::new(),
    }
}

// A cost map entry with LiteLLM's flat rates for the models the reference request ranks.
pub(crate) const COST_MAP: &str = r#"{
    "claude-opus-5": {
        "litellm_provider": "anthropic",
        "input_cost_per_token": 0.000005,
        "output_cost_per_token": 0.000025,
        "cache_read_input_token_cost": 0.0000005,
        "cache_creation_input_token_cost": 0.00000625
    },
    "claude-haiku-4-5": {
        "litellm_provider": "anthropic",
        "input_cost_per_token": 0.000001,
        "output_cost_per_token": 0.000005,
        "cache_read_input_token_cost": 0.0000001,
        "cache_creation_input_token_cost": 0.00000125
    },
    "claude-sonnet-5": {
        "litellm_provider": "anthropic",
        "input_cost_per_token": 0.000003,
        "output_cost_per_token": 0.000015,
        "cache_read_input_token_cost": 0.0000003,
        "cache_creation_input_token_cost": 0.00000375
    },
    "azure/gpt-4.1": {
        "litellm_provider": "azure",
        "input_cost_per_token": 0.000002,
        "output_cost_per_token": 0.000008,
        "cache_read_input_token_cost": 0.0000005
    },
    "free-model": {
        "litellm_provider": "anthropic",
        "input_cost_per_token": 0.0,
        "output_cost_per_token": 0.0,
        "cache_read_input_token_cost": 0.0,
        "cache_creation_input_token_cost": 0.0
    }
}"#;

pub(crate) struct CostMapInfo;

impl ModelInfoLookup for CostMapInfo {
    fn get_model_info(
        &self,
        model: &str,
        model_cost: &JsonObject,
        _keys: &mut ModelCostKeys,
    ) -> impl Future<Output = Option<JsonObject>> + Send {
        let bare = model
            .split_once('/')
            .map_or(model, |(_provider, rest)| rest);
        let found = [model, bare]
            .into_iter()
            .find_map(|key| match model_cost.get(key) {
                Some(Json::Object(entry)) => Some((key, entry)),
                _ => None,
            });
        ready(found.map(|(key, entry)| {
            let mut info = entry.clone();
            info.insert("key".to_owned(), Json::Text(key.to_owned()));
            for field in ["input_cost_per_token", "output_cost_per_token"] {
                info.entry(field.to_owned())
                    .or_insert_with(|| Json::Number(Number::from(0_u8)));
            }
            info
        }))
    }

    fn clear_caches(&self) {}
}

// A catalog price lookup over the same fixtures, used only where a candidate prices off the public rate.
pub(crate) struct Prices {
    entries: JsonObject,
}

impl Prices {
    pub(crate) fn new() -> Self {
        Self {
            entries: object(COST_MAP),
        }
    }
}

fn price_record(entry: &Json) -> Option<PriceRecord> {
    let encoded = serde_json::to_value(entry).ok()?;
    serde_json::from_value(encoded).ok()
}

impl PriceLookup for Prices {
    fn effective_model_info(
        &self,
        model: &str,
        custom_llm_provider: Option<&str>,
    ) -> Option<PriceRecord> {
        let key = custom_llm_provider.map_or_else(
            || model.to_owned(),
            |provider| format!("{provider}/{model}"),
        );
        price_record(self.entries.get(&key).or_else(|| self.entries.get(model))?)
    }

    fn raw_cost_map_entry(&self, key: &str) -> Option<PriceRecord> {
        price_record(self.entries.get(key)?)
    }

    // The reference path always supplies a priced model, so this lookup is only a fallback.
    fn effective_priced_model(
        &self,
        _model: &str,
        _custom_llm_provider: Option<&str>,
    ) -> Option<PricedModel> {
        None
    }
}

#[derive(Clone, Default)]
pub(crate) struct TestClock(Arc<Mutex<f64>>);

impl TestClock {
    pub(crate) fn at(now: f64) -> Self {
        Self(Arc::new(Mutex::new(now)))
    }

    pub(crate) fn set(&self, now: f64) {
        let mut current = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        *current = now;
    }
}

impl Clock for TestClock {
    fn now(&self) -> f64 {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[derive(Clone)]
pub(crate) struct ScriptedCounter {
    calls: Arc<Mutex<Vec<String>>>,
    bases: Arc<Mutex<Vec<String>>>,
    values: Arc<Mutex<VecDeque<Option<i64>>>>,
}

impl ScriptedCounter {
    pub(crate) fn new<Values>(values: Values) -> Self
    where
        Values: IntoIterator<Item = Option<i64>>,
    {
        Self {
            calls: Arc::new(Mutex::new(Vec::new())),
            bases: Arc::new(Mutex::new(Vec::new())),
            values: Arc::new(Mutex::new(values.into_iter().collect())),
        }
    }

    pub(crate) fn fixed(tokens: i64) -> Self {
        let mut values = VecDeque::new();
        for _ in 0..16 {
            values.push_back(Some(tokens));
        }
        Self::new(values)
    }

    pub(crate) fn calls(&self) -> usize {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    pub(crate) fn api_bases(&self) -> Vec<String> {
        self.bases
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl TokenCounter for ScriptedCounter {
    async fn count(
        &self,
        model: &str,
        _api_key: &SecretString,
        _body: &Json,
        api_base: &str,
    ) -> Option<i64> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(model.to_owned());
        self.bases
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(api_base.to_owned());
        self.values
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
            .unwrap_or(None)
    }
}

#[derive(Clone)]
pub(crate) struct DelayedCounter {
    delay: Duration,
    tokens: i64,
}

impl DelayedCounter {
    pub(crate) const fn new(delay: Duration, tokens: i64) -> Self {
        Self { delay, tokens }
    }
}

impl TokenCounter for DelayedCounter {
    async fn count(
        &self,
        _model: &str,
        _api_key: &SecretString,
        _body: &Json,
        _api_base: &str,
    ) -> Option<i64> {
        tokio::time::sleep(self.delay).await;
        Some(self.tokens)
    }
}

#[derive(Clone)]
pub(crate) struct BlockingCounter {
    entered: watch::Sender<usize>,
    release: Arc<Semaphore>,
}

impl BlockingCounter {
    pub(crate) fn new() -> Self {
        let (entered, _receiver) = watch::channel(0_usize);
        Self {
            entered,
            release: Arc::new(Semaphore::new(0)),
        }
    }

    pub(crate) fn entered(&self) -> usize {
        *self.entered.borrow()
    }

    pub(crate) async fn wait_for(&self, count: usize) -> bool {
        let mut receiver = self.entered.subscribe();
        let waited = tokio::time::timeout(
            Duration::from_secs(2),
            receiver.wait_for(|entered| *entered >= count),
        )
        .await;
        matches!(waited, Ok(Ok(_)))
    }

    pub(crate) fn release(&self, permits: usize) {
        self.release.add_permits(permits);
    }
}

impl TokenCounter for BlockingCounter {
    async fn count(
        &self,
        _model: &str,
        _api_key: &SecretString,
        _body: &Json,
        _api_base: &str,
    ) -> Option<i64> {
        self.entered.send_modify(|entered| *entered += 1);
        let _permit = self.release.acquire().await.ok()?;
        Some(1)
    }
}

pub(crate) fn registry() -> ModelRegistry {
    ModelRegistry {
        model_cost: object(COST_MAP),
        runtime_registered: ModelCostEntries::new(),
        provider_sets: ProviderModelSets::default(),
        keys: ModelCostKeys::default(),
        live_replay: None,
    }
}

pub(crate) fn database() -> jiff::tz::TimeZoneDatabase {
    jiff::tz::TimeZoneDatabase::none()
}

pub(crate) fn moment() -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::from_timestamp(1_700_000_000, 0).expect("a valid instant")
}

pub(crate) struct Thinking(pub(crate) bool);

impl ThinkingCacheSupport for Thinking {
    fn preserves_thinking_cache(&self, _model: &str) -> impl Future<Output = bool> + Send {
        ready(self.0)
    }
}

pub(crate) struct Minimum(pub(crate) i64);

impl MinimumCacheTokens for Minimum {
    fn minimum_tokens(&self, _model: &str) -> i64 {
        self.0
    }
}

#[derive(Clone, Default)]
pub(crate) struct Router {
    pub(crate) deployments: Vec<DeploymentSpec>,
    pub(crate) prices: BTreeMap<String, JsonObject>,
}

impl BaselineRouter for Router {
    fn deployment(&self, deployment_id: &str) -> Option<DeploymentSpec> {
        self.deployments
            .iter()
            .find(|deployment| deployment.id() == Some(deployment_id))
            .cloned()
    }

    fn prices(
        &self,
        deployment_id: Option<&str>,
        _model: &str,
    ) -> impl Future<Output = Option<JsonObject>> + Send {
        ready(deployment_id.and_then(|id| self.prices.get(id).cloned()))
    }
}

pub(crate) type TestCollector = Collector<TestClock, Router, ScriptedCounter, Thinking, Minimum>;

pub(crate) fn collector(
    clock: TestClock,
    router: Router,
    counter: ScriptedCounter,
) -> TestCollector {
    Collector::new(clock, router, counter, Thinking(true), Minimum(1024))
}

pub(crate) const BASELINE_DEPLOYMENT: &str =
    r#"{"model": "anthropic/claude-opus-5", "api_key": "test-selected"}"#;
pub(crate) const BASELINE_INFO: &str = r#"{"id": "baseline"}"#;

pub(crate) fn router_with_baseline() -> Router {
    let mut prices = BTreeMap::new();
    prices.insert(
        "baseline".to_owned(),
        object(
            r#"{"input_cost_per_token": 0.000005, "output_cost_per_token": 0.000025,
                "cache_read_input_token_cost": 0.0000005, "cache_creation_input_token_cost": 0.00000625}"#,
        ),
    );
    Router {
        deployments: vec![spec("opus", BASELINE_DEPLOYMENT, BASELINE_INFO)],
        prices,
    }
}

pub(crate) fn route() -> RouteStamp {
    RouteStamp {
        router_name: "test-router".to_owned(),
        baseline_model: "anthropic/claude-opus-5".to_owned(),
        baseline_deployment_id: "baseline".to_owned(),
    }
}

pub(crate) fn request<'request>(route: &'request RouteStamp) -> PreCallRequest<'request> {
    PreCallRequest {
        route: Some(route),
        call_type: CallType::AnthropicMessages,
        caller_hash: "caller-hash",
        metadata_session: None,
        session_id: Some("baseline-session"),
        call_session_id: None,
        internal_call: false,
        request_id: "req-1",
        started_at: 90.0,
    }
}

pub(crate) fn headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert("x-api-key", HeaderValue::from_static("test-selected"));
    headers
}

pub(crate) fn usage(text: &str) -> Usage {
    serde_json::from_str(text).expect("the fixture is a usage object")
}

pub(crate) const BODY: &str = r#"{"model":"claude-opus-5","max_tokens":5,"messages":[{"role":"user","content":[{"type":"text","text":"hello","cache_control":{"type":"ephemeral"}}]},{"role":"assistant","content":"world"}]}"#;
pub(crate) const TWO_PREFIXES: &str = r#"{"model":"claude-opus-5","max_tokens":5,"messages":[{"role":"user","content":[{"type":"text","text":"hello","cache_control":{"type":"ephemeral"}}]},{"role":"assistant","content":[{"type":"text","text":"world","cache_control":{"type":"ephemeral"}}]},{"role":"user","content":"again"}]}"#;
pub(crate) const THINKING_BODY: &str = r#"{"model":"claude-opus-5","max_tokens":5,"messages":[{"role":"user","content":[{"type":"text","text":"hello","cache_control":{"type":"ephemeral"}}]},{"role":"assistant","content":[{"type":"thinking","thinking":"t","signature":"s"}]},{"role":"user","content":[{"type":"text","text":"again","cache_control":{"type":"ephemeral"}}]}]}"#;
pub(crate) const PLAIN_BODY: &str =
    r#"{"model":"claude-opus-5","max_tokens":5,"messages":[{"role":"user","content":"hello"}]}"#;

pub(crate) const CACHED_USAGE: &str = r#"{"prompt_tokens": 20000, "completion_tokens": 10, "total_tokens": 20010,
    "cache_read_input_tokens": 19000, "cache_creation_input_tokens": 1000}"#;
pub(crate) const PLAIN_USAGE: &str =
    r#"{"prompt_tokens": 20000, "completion_tokens": 10, "total_tokens": 20010}"#;

pub(crate) fn event<'event>(
    wire: WireRequest<'event>,
    usage: &'event Usage,
    body: &'event str,
) -> CompletionEvent<'event> {
    CompletionEvent {
        status_code: 200,
        wire,
        body,
        provider: "anthropic",
        stream: false,
        prompt_cache_response_complete: false,
        cache_hit: false,
        completion_start_time: 95.0,
        usage: Some(usage),
        router_model_id: Some("baseline"),
    }
}

pub(crate) async fn finish_plain<C, R, T, S, M>(
    collector: &Collector<C, R, T, S, M>,
    log: &mut BaselineLog,
) where
    C: Clock,
    R: BaselineRouter,
    T: TokenCounter,
    S: ThinkingCacheSupport,
    M: MinimumCacheTokens,
{
    let url = Url::parse(MESSAGES_URL).expect("the messages url parses");
    let headers = headers();
    let usage = usage(PLAIN_USAGE);
    let event = event(
        WireRequest {
            headers: &headers,
            url: &url,
        },
        &usage,
        PLAIN_BODY,
    );
    collector.finalize(log, &event).await;
}

pub(crate) async fn resolve(
    registry: ModelRegistry,
    deployments: &[DeploymentSpec],
    groups: &[&str],
) -> Option<Baseline> {
    let world = World::new();
    let resolution = world.resolution();
    let prices = Prices::new();
    let database = database();
    let mut store = registry;
    let mut resolver = BaselineResolver {
        deployments,
        registry: &mut store,
        lookup: &CostMapInfo,
        prices: &prices,
        database: &database,
    };
    resolver.resolve(groups, &resolution, moment()).await
}
