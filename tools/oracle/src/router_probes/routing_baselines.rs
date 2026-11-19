use std::collections::{BTreeMap, BTreeSet};
use std::future::{Future, ready};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use betterlite_anthropic::cache_aware_routing::services::MinimumCacheTokens;
use betterlite_anthropic::cache_prediction_targets::counting::TokenCounter;
use betterlite_anthropic::cache_prediction_targets::plan_counting::ThinkingCacheSupport;
use betterlite_anthropic::cache_prediction_targets::target::WireRequest;
use betterlite_models::baseline_history::model::{BaselineObservation, Outcome};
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
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::routing_baselines::baseline::{
    Baseline, BaselineResolver, hardest_tier_models,
};
use betterlite_router::routing_baselines::collector::{
    BaselineLog, BaselineRouter, CapturedObservation, Clock, Collector, CompletionEvent,
    PreCallRequest, RouteStamp,
};
use betterlite_router::routing_baselines::pricing::deployment_model_info;
use betterlite_router::tier_definitions::model::{TierModelEntry, TierPool, TierSet};
use chrono::{DateTime, Utc};
use http::{HeaderMap, HeaderValue};
use indexmap::IndexMap;
use rust_decimal::Decimal;
use secrecy::SecretString;
use serde::{Deserialize, Serialize};
use tokio::runtime::Builder;
use url::Url;

use crate::router_probes::ProbeOutput;
use crate::router_probes::error::OperationError;
use crate::router_probes::random::InjectedRandom;

const SCOPE_PREFIX: &str = "autorouter-baseline:v3:";
const MESSAGES_PATH: &str = "/v1/messages";
const DEFAULT_BASE: &str = "https://api.anthropic.com";
const DEFAULT_MINIMUM: i64 = 1024;
// one triple per counted request: the full body first, then the two prefixes, which must not exceed it
const COUNT_BATCHES: [[i64; 3]; 2] = [[5_000, 3_000, 3_000], [7_000, 6_000, 6_000]];
const COUNT_FALLBACK: i64 = 9_000;
const REFERENCE_SECONDS: i64 = 1_700_000_000;
const MILLIS_PER_SECOND: f64 = 1_000.0;

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
    pub caller_hash: String,
    pub request_id: String,
    #[serde(default)]
    pub catalog: BTreeMap<String, JsonObject>,
    #[serde(default)]
    pub deployments: Vec<DeploymentInput>,
    #[serde(default)]
    pub tiers: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub route: Option<RouteInput>,
    #[serde(default)]
    pub steps: Vec<StepInput>,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DeploymentInput {
    pub model_name: String,
    pub model: String,
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub api_base: Option<String>,
    #[serde(default)]
    pub custom_llm_provider: Option<String>,
    #[serde(default)]
    pub base_model: Option<String>,
    #[serde(default)]
    pub info_base_model: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RouteInput {
    pub router_name: String,
    pub baseline_model: String,
    pub baseline_deployment_id: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StepKind {
    Select,
    Retry,
    Finish,
    Invalidate,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct StepInput {
    pub kind: StepKind,
    pub status_code: u16,
    pub provider: String,
    pub body: String,
    #[serde(default)]
    pub now_millis: i64,
    #[serde(default)]
    pub started_millis: i64,
    #[serde(default)]
    pub completion_millis: i64,
    #[serde(default)]
    pub session: Option<String>,
    #[serde(default)]
    pub stream: bool,
    #[serde(default)]
    pub complete_stream: bool,
    #[serde(default)]
    pub cache_hit: bool,
    #[serde(default)]
    pub router_model_id: Option<String>,
    #[serde(default)]
    pub prompt_tokens: i64,
    #[serde(default)]
    pub completion_tokens: i64,
    #[serde(default)]
    pub reason: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Output {
    pub baseline: Option<BaselineView>,
    pub steps: Vec<StepView>,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BaselineView {
    pub model: String,
    pub deployment_id: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct StepView {
    pub capture: Option<CaptureView>,
    pub observation: Option<ObservationView>,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CaptureView {
    pub scope_prefix: bool,
    pub scope_length: usize,
    pub api_key: String,
    pub session_id: String,
    pub router_name: String,
    pub baseline_model: String,
    pub model: String,
    pub prices_key: Option<String>,
    pub observation: ObservationView,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ObservationView {
    pub request_id: String,
    pub started_millis: i64,
    pub available_millis: i64,
    pub outcome: String,
    pub baseline_equivalent: bool,
    pub minimum_cache_tokens: i64,
    pub reason: Option<String>,
    pub prompt_tokens: Option<i64>,
    pub plan_total_tokens: Option<i64>,
    pub plan_prefix_tokens: Vec<i64>,
}

fn seconds(millis: i64) -> f64 {
    Decimal::from(millis).to_f64().unwrap_or_default() / MILLIS_PER_SECOND
}

fn millis(at: f64) -> i64 {
    Decimal::from_f64_retain(at * MILLIS_PER_SECOND)
        .and_then(|scaled| scaled.to_i64())
        .unwrap_or_default()
}

fn bare(model: &str) -> &str {
    model
        .split_once('/')
        .map_or(model, |(_provider, rest)| rest)
}

fn outcome_name(outcome: Outcome) -> &'static str {
    match outcome {
        Outcome::Complete => "complete",
        Outcome::Uncertain => "uncertain",
        Outcome::ResponseCache => "response_cache",
    }
}

fn observation_view(observation: &BaselineObservation) -> ObservationView {
    ObservationView {
        request_id: observation.request_id.clone(),
        started_millis: millis(observation.started_at),
        available_millis: millis(observation.available_at),
        outcome: outcome_name(observation.outcome).to_owned(),
        baseline_equivalent: observation.baseline_equivalent,
        minimum_cache_tokens: observation.minimum_cache_tokens,
        reason: observation.reason.clone(),
        prompt_tokens: observation.usage.as_ref().map(|usage| usage.prompt_tokens),
        plan_total_tokens: observation.plan.as_ref().map(|plan| plan.total_tokens),
        plan_prefix_tokens: observation.plan.as_ref().map_or_else(Vec::new, |plan| {
            plan.breakpoints
                .iter()
                .map(|marker| marker.prefix_tokens)
                .collect()
        }),
    }
}

fn capture_view(capture: &CapturedObservation) -> CaptureView {
    CaptureView {
        scope_prefix: capture.scope.starts_with(SCOPE_PREFIX),
        scope_length: capture.scope.len(),
        api_key: capture.api_key_hash.clone(),
        session_id: capture.session_id.clone(),
        router_name: capture.router_name.clone(),
        baseline_model: capture.baseline_model.clone(),
        model: capture.model.clone(),
        prices_key: capture
            .prices
            .as_ref()
            .and_then(|prices| match prices.get("key") {
                Some(Json::Text(key)) => Some(key.clone()),
                _ => None,
            }),
        observation: observation_view(&capture.observation),
    }
}

fn observed(log: &BaselineLog) -> StepView {
    StepView {
        capture: None,
        observation: log
            .observation
            .as_ref()
            .map(|capture| observation_view(&capture.observation)),
    }
}

#[derive(Clone)]
struct ProbeClock(Arc<Mutex<f64>>);

impl ProbeClock {
    fn set(&self, now: f64) {
        *self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = now;
    }
}

impl Clock for ProbeClock {
    fn now(&self) -> f64 {
        *self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

struct ProbeCounter(AtomicUsize);

impl TokenCounter for ProbeCounter {
    async fn count(&self, _model: &str, _api_key: &SecretString, _body: &Json) -> Option<i64> {
        let index = self.0.fetch_add(1, Ordering::Relaxed);
        let batch = index / COUNT_BATCHES[0].len();
        let offset = index % COUNT_BATCHES[0].len();
        Some(
            COUNT_BATCHES
                .get(batch)
                .map_or(COUNT_FALLBACK, |values| values[offset]),
        )
    }
}

struct Thinking;

impl ThinkingCacheSupport for Thinking {
    fn preserves_thinking_cache(&self, _model: &str) -> impl Future<Output = bool> + Send {
        ready(true)
    }
}

struct Minimum<'input>(&'input BTreeMap<String, JsonObject>);

impl MinimumCacheTokens for Minimum<'_> {
    fn minimum_tokens(&self, model: &str) -> i64 {
        let configured =
            self.0
                .get(bare(model))
                .and_then(|entry| match entry.get("prompt_cache_min_tokens") {
                    Some(Json::Number(tokens)) => tokens.as_i64(),
                    _ => None,
                });
        configured.unwrap_or(DEFAULT_MINIMUM)
    }
}

// The case's catalog answers both lookups: the model-info one the cost engine reads and the priced one the rates come from.
struct Catalog {
    entries: BTreeMap<String, JsonObject>,
}

fn price_record(entry: &JsonObject) -> Option<PriceRecord> {
    serde_json::from_value(serde_json::to_value(entry).ok()?).ok()
}

fn priced_info(entry: &JsonObject, key: &str) -> JsonObject {
    let mut info = entry.clone();
    info.insert("key".to_owned(), Json::Text(key.to_owned()));
    info
}

impl ModelInfoLookup for Catalog {
    fn get_model_info(
        &self,
        model: &str,
        model_cost: &JsonObject,
        _keys: &mut ModelCostKeys,
    ) -> impl Future<Output = Option<JsonObject>> + Send {
        let found = [model, bare(model)]
            .into_iter()
            .find_map(|key| match model_cost.get(key) {
                Some(Json::Object(entry)) => Some(priced_info(entry, key)),
                _ => None,
            });
        ready(found)
    }

    fn clear_caches(&self) {}
}

impl PriceLookup for Catalog {
    fn effective_model_info(&self, model: &str, provider: Option<&str>) -> Option<PriceRecord> {
        let qualified = provider.map_or_else(|| model.to_owned(), |name| format!("{name}/{model}"));
        price_record(
            self.entries
                .get(&qualified)
                .or_else(|| self.entries.get(model))?,
        )
    }

    fn raw_cost_map_entry(&self, key: &str) -> Option<PriceRecord> {
        price_record(self.entries.get(key)?)
    }

    fn effective_priced_model(&self, _model: &str, _provider: Option<&str>) -> Option<PricedModel> {
        None
    }
}

struct ProbeRouter<'input> {
    deployments: &'input [DeploymentSpec],
    entries: &'input BTreeMap<String, JsonObject>,
}

impl BaselineRouter for ProbeRouter<'_> {
    fn deployment(&self, deployment_id: &str) -> Option<DeploymentSpec> {
        self.deployments
            .iter()
            .find(|deployment| deployment.id() == Some(deployment_id))
            .cloned()
    }

    fn prices(
        &self,
        deployment_id: Option<&str>,
        model: &str,
    ) -> impl Future<Output = Option<JsonObject>> + Send {
        let deployment = deployment_id.map(str::to_owned);
        let name = model.to_owned();
        let catalog = Catalog {
            entries: self.entries.clone(),
        };
        let mut registry = ModelRegistry {
            model_cost: self.entries.clone(),
            runtime_registered: ModelCostEntries::new(),
            provider_sets: ProviderModelSets::default(),
            keys: ModelCostKeys::default(),
            live_replay: None,
        };
        async move { deployment_model_info(deployment.as_deref(), &name, &mut registry, &catalog).await }
    }
}

fn deployment_spec(deployment: &DeploymentInput) -> DeploymentSpec {
    let mut params = JsonObject::new();
    params.insert("model".to_owned(), Json::Text(deployment.model.clone()));
    for (name, value) in [
        ("api_key", &deployment.api_key),
        ("api_base", &deployment.api_base),
        ("custom_llm_provider", &deployment.custom_llm_provider),
        ("base_model", &deployment.base_model),
    ] {
        if let Some(value) = value {
            params.insert(name.to_owned(), Json::Text(value.clone()));
        }
    }
    let mut info = JsonObject::new();
    for (name, value) in [
        ("id", &deployment.id),
        ("base_model", &deployment.info_base_model),
    ] {
        if let Some(value) = value {
            info.insert(name.to_owned(), Json::Text(value.clone()));
        }
    }
    DeploymentSpec {
        model_name: deployment.model_name.clone(),
        litellm_params: params,
        model_info: info,
        extra: JsonObject::new(),
    }
}

fn route_deployment<'input>(input: &'input Input) -> Option<&'input DeploymentInput> {
    let route = input.route.as_ref()?;
    input
        .deployments
        .iter()
        .find(|deployment| deployment.id.as_deref() == Some(route.baseline_deployment_id.as_str()))
}

fn pre_call_request<'input>(
    input: &'input Input,
    route: Option<&'input RouteStamp>,
    step: &'input StepInput,
) -> PreCallRequest<'input> {
    PreCallRequest {
        route,
        caller_hash: &input.caller_hash,
        metadata_session: None,
        session_id: step.session.as_deref(),
        call_session_id: None,
        internal_call: false,
        request_id: &input.request_id,
        started_at: seconds(step.started_millis),
    }
}

fn usage_of(step: &StepInput) -> Usage {
    Usage {
        prompt_tokens: step.prompt_tokens,
        completion_tokens: step.completion_tokens,
        total_tokens: step.prompt_tokens + step.completion_tokens,
        prompt_tokens_details: None,
        cache_read_input_tokens: None,
        cache_creation_input_tokens: None,
        extra: Default::default(),
    }
}

fn completion_event<'input>(
    step: &'input StepInput,
    usage: &'input Usage,
    wire: WireRequest<'input>,
) -> CompletionEvent<'input> {
    CompletionEvent {
        status_code: step.status_code,
        wire,
        body: &step.body,
        provider: &step.provider,
        stream: step.stream,
        prompt_cache_response_complete: step.complete_stream,
        cache_hit: step.cache_hit,
        completion_start_time: seconds(step.completion_millis),
        usage: Some(usage),
        router_model_id: step.router_model_id.as_deref(),
    }
}

fn tier_set(tiers: &BTreeMap<String, Vec<String>>) -> TierSet {
    let pools = tiers
        .iter()
        .map(|(name, models)| {
            let entries = models
                .iter()
                .map(|model| TierModelEntry {
                    model_name: model.clone(),
                    params: IndexMap::new(),
                })
                .collect();
            (name.clone(), TierPool::Pool(entries))
        })
        .collect();
    TierSet {
        definitions: None,
        pools,
        labels: BTreeMap::new(),
        non_reasoning: false,
        fallback: None,
    }
}

async fn resolve_baseline(
    input: &Input,
    deployments: &[DeploymentSpec],
    resolution: &ResolutionContext<'_>,
) -> Result<Option<BaselineView>, String> {
    if input.tiers.is_empty() {
        return Ok(None);
    }
    let groups = hardest_tier_models(&tier_set(&input.tiers));
    let names: Vec<&str> = groups.iter().map(String::as_str).collect();
    let mut registry = ModelRegistry {
        model_cost: input.catalog.clone(),
        runtime_registered: ModelCostEntries::new(),
        provider_sets: ProviderModelSets::default(),
        keys: ModelCostKeys::default(),
        live_replay: None,
    };
    let catalog = Catalog {
        entries: input.catalog.clone(),
    };
    let database = jiff::tz::TimeZoneDatabase::none();
    let moment: DateTime<Utc> = DateTime::from_timestamp(REFERENCE_SECONDS, 0)
        .ok_or_else(|| "the reference moment is outside the calendar".to_owned())?;
    let mut resolver = BaselineResolver {
        deployments,
        registry: &mut registry,
        lookup: &catalog,
        prices: &catalog,
        database: &database,
    };
    let baseline: Option<Baseline> = resolver.resolve(&names, resolution, moment).await;
    Ok(baseline.map(|chosen| BaselineView {
        model: chosen.model,
        deployment_id: chosen.deployment_id,
    }))
}

async fn run_scenario(input: &Input) -> Result<Output, String> {
    let bundled: Arc<ModelCatalog> = BundledCatalog::default().get();
    let empty: BTreeSet<String> = BTreeSet::new();
    let environment: BTreeMap<String, String> = BTreeMap::new();
    let resolution = ResolutionContext {
        catalog: bundled.as_ref(),
        known_model_names: &empty,
        custom_providers: &empty,
        environment: &environment,
        registry: JSONProviderRegistry::load(),
        policies: ProviderPolicies::default(),
        globals: GlobalCredentials::default(),
    };
    let specs: Vec<DeploymentSpec> = input.deployments.iter().map(deployment_spec).collect();
    let clock = ProbeClock(Arc::new(Mutex::new(0.0)));
    let collector = Collector::new(
        clock.clone(),
        ProbeRouter {
            deployments: &specs,
            entries: &input.catalog,
        },
        ProbeCounter(AtomicUsize::new(0)),
        Thinking,
        Minimum(&input.catalog),
    );
    let route = input.route.as_ref().map(|route| RouteStamp {
        router_name: route.router_name.clone(),
        baseline_model: route.baseline_model.clone(),
        baseline_deployment_id: route.baseline_deployment_id.clone(),
    });
    let mut log = BaselineLog::default();
    let mut steps = Vec::with_capacity(input.steps.len());
    for step in &input.steps {
        clock.set(seconds(step.now_millis));
        let request = pre_call_request(input, route.as_ref(), step);
        match step.kind {
            StepKind::Select => {
                log = BaselineLog::default();
                collector.pre_call(&mut log, &request, &resolution).await;
                steps.push(StepView {
                    capture: log
                        .context
                        .as_ref()
                        .map(|context| capture_view(&context.capture)),
                    observation: None,
                });
            }
            StepKind::Retry => {
                collector.pre_call(&mut log, &request, &resolution).await;
                steps.push(observed(&log));
            }
            StepKind::Finish => {
                let deployment = route_deployment(input);
                let base = deployment
                    .and_then(|entry| entry.api_base.as_deref())
                    .unwrap_or(DEFAULT_BASE);
                let key = deployment
                    .and_then(|entry| entry.api_key.as_deref())
                    .unwrap_or_default();
                let mut headers = HeaderMap::new();
                let header = HeaderValue::from_str(key).map_err(|error| error.to_string())?;
                headers.insert("x-api-key", header);
                let url = Url::parse(&format!("{base}{MESSAGES_PATH}"))
                    .map_err(|error| error.to_string())?;
                let wire = WireRequest {
                    headers: &headers,
                    url: &url,
                };
                let usage = usage_of(step);
                collector
                    .finalize(&mut log, &completion_event(step, &usage, wire))
                    .await;
                steps.push(observed(&log));
            }
            StepKind::Invalidate => {
                collector.invalidate(&mut log, &step.reason);
                steps.push(observed(&log));
            }
        }
    }
    Ok(Output {
        baseline: resolve_baseline(input, &specs, &resolution).await?,
        steps,
    })
}

pub(crate) fn run(
    input: &Input,
    _random: &mut InjectedRandom<'_>,
) -> Result<ProbeOutput, OperationError> {
    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| invalid(&error.to_string()))?;
    let output = runtime
        .block_on(run_scenario(input))
        .map_err(|error| invalid(&error))?;
    Ok(ProbeOutput::RoutingBaselines(output))
}

fn invalid(message: &str) -> OperationError {
    OperationError::InvalidRequest {
        message: message.to_owned(),
    }
}
