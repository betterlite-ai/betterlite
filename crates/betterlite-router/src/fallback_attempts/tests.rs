#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::convert::Infallible;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_config::sections::fallback_plans::Settings;
use betterlite_config::sections::fallback_plans::chains::{
    FallbackChainEntry, FallbackTarget, ParameterizedTarget,
};
use betterlite_error::error::{ErrorClass, ErrorContext, class_message};
use betterlite_models::catalog::{ModelCatalog, UnknownFields};
use betterlite_models::decisions::Json;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::model_registration::JsonObject;
use indexmap::IndexMap;
use rand::{Rng, TryRng};
use tokio_util::sync::CancellationToken;

use crate::fallback_attempts::engine::attempts::run_async_fallback;
use crate::fallback_attempts::engine::{
    ChainHop, FailedHop, FallbackRun, FallbackSuccessors, RetrySettings, Walk, run as fallback_run,
};
use crate::fallback_attempts::error::FallbackError;
use crate::fallback_attempts::hops::{
    FallbackAccessCheck, FallbackBudgetCheck, HopRequest, HopSource,
};
use crate::fallback_attempts::metadata;
use crate::fallback_observations::observer::{
    FallbackEvent, FallbackObservationError, FallbackObserver, FallbackOutcome,
};
use crate::fallback_plans::chains::{ProviderNames, resolve_for_lookup_groups};
use crate::fallback_plans::groups::fallback_lookup_groups;
use crate::retry_policy::backoff::BackoffSettings;
use crate::retry_policy::eligibility::Availability;
use crate::retry_policy::policy::RetryPolicies;
use crate::router_core::error::RoutingError;
use crate::router_core::headers::Response;
use crate::router_predicates::JsonMap;
use crate::routing_retries::attempt::{
    AttemptDispatch, AttemptFailure, AttemptRequest, ProviderFailure,
};
use crate::routing_timeouts::plan::TimeoutPlan;
use crate::routing_timeouts::seconds::Seconds;

#[path = "tests/behaviors.rs"]
mod behaviors;
#[path = "tests/boundaries.rs"]
mod boundaries;

const CATALOG: &str = r#"{"gpt-4": {"litellm_provider": "openai"}}"#;
const GROUP: &str = "gpt-4o";
const BACKOFF: BackoffSettings = BackoffSettings {
    initial_retry_delay: 0.5,
    max_retry_delay: 8.0,
    jitter: 0.75,
    min_timeout: 0.0,
};

#[tokio::test(start_paused = true)]
async fn fallback_attempts_behaviors() {
    behaviors::run().await;
}

#[tokio::test(start_paused = true)]
async fn fallback_attempts_boundaries() {
    boundaries::run().await;
}

fn answer() -> Response {
    Response::Object(JsonObject::new())
}

fn failure(message: &str) -> ErrorClass {
    ErrorClass::InternalServer(Box::new(ErrorContext {
        message: message.to_owned(),
        model: None,
        provider: None,
        max_retries: None,
        num_retries: None,
        body_type: None,
        body_param: None,
        body_code: None,
    }))
}

fn name(target: &str) -> FallbackTarget {
    FallbackTarget::Model(target.to_owned())
}

// a wire-shaped fallback entry, parsed the way the configuration crates see it
pub(super) fn j(source: &str) -> Json {
    serde_json::from_str(source).unwrap()
}

fn parameterized(model: &str, parameters: &[(&str, Json)]) -> FallbackTarget {
    FallbackTarget::Parameters(ParameterizedTarget {
        model: model.to_owned(),
        parameters: parameters
            .iter()
            .map(|(key, value)| ((*key).to_owned(), serde_json::to_value(value).unwrap()))
            .collect(),
    })
}

fn group(name: &str, targets: Vec<FallbackTarget>) -> FallbackChainEntry {
    FallbackChainEntry::Group(IndexMap::from([(name.to_owned(), targets)]))
}

// every draw is 0, so no backoff carries jitter
pub(super) struct ZeroDraws {
    pub draws: usize,
}

impl TryRng for ZeroDraws {
    type Error = Infallible;

    fn try_next_u32(&mut self) -> Result<u32, Infallible> {
        self.draws = self.draws.saturating_add(1);
        Ok(0)
    }

    fn try_next_u64(&mut self) -> Result<u64, Infallible> {
        self.draws = self.draws.saturating_add(1);
        Ok(0)
    }

    fn try_fill_bytes(&mut self, dst: &mut [u8]) -> Result<(), Infallible> {
        dst.fill(0);
        Ok(())
    }
}

// one provider call's scripted answer: a failure class, or a success when it is None
#[derive(Clone)]
pub(super) struct Step {
    pub error: Option<ErrorClass>,
}

impl Step {
    pub fn ok() -> Self {
        Self { error: None }
    }

    pub fn failed(message: &str) -> Self {
        Self {
            error: Some(failure(message)),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Call {
    pub group: String,
    pub model: Option<String>,
    pub attempted_fallbacks: Option<i64>,
    pub original_model_group: Option<String>,
    pub metadata_model_group: Option<String>,
    pub fallback_depth: Option<i64>,
    pub max_fallbacks: Option<i64>,
    pub target_order: Option<Json>,
    pub messages: Option<String>,
}

pub(super) struct Script {
    pub steps: VecDeque<Step>,
    pub calls: Vec<Call>,
}

#[derive(Default)]
pub(super) struct Accesses {
    pub denied: Vec<String>,
    pub allowed: Mutex<Vec<String>>,
}

#[async_trait]
impl FallbackAccessCheck for Accesses {
    async fn authorized(&self, model_group: &str, _request: &JsonMap) -> bool {
        self.allowed.lock().unwrap().push(model_group.to_owned());
        !self.denied.iter().any(|denied| denied == model_group)
    }
}

#[derive(Default)]
pub(super) struct Budgets {
    pub over: Vec<String>,
    pub checked: Mutex<Vec<String>>,
}

#[async_trait]
impl FallbackBudgetCheck for Budgets {
    async fn within_budget(&self, model_group: &str, _request: &JsonMap) -> bool {
        self.checked.lock().unwrap().push(model_group.to_owned());
        !self.over.iter().any(|over| over == model_group)
    }
}

#[derive(Default)]
pub(super) struct Events {
    pub seen: Mutex<Vec<(FallbackOutcome, String)>>,
    pub exceptions: Mutex<Vec<String>>,
}

#[async_trait]
impl FallbackObserver for Events {
    async fn log_success_fallback_event(
        &self,
        event: FallbackEvent<'_>,
    ) -> Result<(), FallbackObservationError> {
        self.seen.lock().unwrap().push((
            FallbackOutcome::Success,
            event.original_model_group.to_owned(),
        ));
        self.exceptions
            .lock()
            .unwrap()
            .push(class_message(event.exception));
        Ok(())
    }

    async fn log_failure_fallback_event(
        &self,
        event: FallbackEvent<'_>,
    ) -> Result<(), FallbackObservationError> {
        self.seen.lock().unwrap().push((
            FallbackOutcome::Failure,
            event.original_model_group.to_owned(),
        ));
        self.exceptions
            .lock()
            .unwrap()
            .push(class_message(event.exception));
        Ok(())
    }
}

pub(super) struct Scripted {
    pub script: Script,
}

pub(super) struct Dispatch<'hop> {
    script: &'hop mut Script,
    hop: &'hop HopRequest,
}

impl HopSource for Scripted {
    type Dispatch<'hop> = Dispatch<'hop>;

    fn dispatch<'hop>(&'hop mut self, hop: &'hop HopRequest) -> Self::Dispatch<'hop> {
        Dispatch {
            script: &mut self.script,
            hop,
        }
    }

    fn model_group_size(&self, _model_group: &str) -> usize {
        1_usize
    }
}

#[async_trait]
impl AttemptDispatch for Dispatch<'_> {
    type Response = Response;

    async fn attempt<R>(
        &mut self,
        _request: AttemptRequest<'_>,
        _random: &mut R,
    ) -> Result<Response, AttemptFailure>
    where
        R: Rng + Send,
    {
        self.script.calls.push(call(self.hop));
        let step = self
            .script
            .steps
            .pop_front()
            .expect("the test scripts every provider call");
        match step.error {
            Some(error) => Err(AttemptFailure::Provider(Box::new(ProviderFailure {
                error,
                deployment_id: Some(String::from("d")),
                deployment_num_retries: None,
                retry_after: None,
            }))),
            None => Ok(answer()),
        }
    }

    async fn availability(&mut self) -> Result<Availability, RoutingError> {
        Ok(Availability {
            healthy_deployments: 1_usize,
            all_deployments: 1_usize,
            context_window_fallbacks: None,
            content_policy_fallbacks: None,
            regular_fallbacks: None,
        })
    }

    fn mock_rate_limit(&mut self, _model_group: &str) -> Result<(), ErrorClass> {
        Ok(())
    }
}

fn call(hop: &HopRequest) -> Call {
    let bucket = metadata::request_metadata(&hop.request);
    let values = &bucket.metadata.values;
    Call {
        group: hop.model_group.clone(),
        model: metadata::model_group(&hop.request).ok().flatten(),
        attempted_fallbacks: bucket_integer(
            &hop.request,
            "metadata",
            metadata::ATTEMPTED_FALLBACKS_KEY,
        ),
        original_model_group: values.original_model_group.clone(),
        metadata_model_group: values.model_group.clone(),
        fallback_depth: integer(&hop.request, "fallback_depth"),
        max_fallbacks: integer(&hop.request, "max_fallbacks"),
        target_order: hop.request.get("_target_order").cloned(),
        messages: text(&hop.request, "messages"),
    }
}

fn text(request: &JsonMap, key: &str) -> Option<String> {
    match request.get(key) {
        Some(Json::Text(value)) => Some(value.clone()),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            None
        }
    }
}

fn integer(request: &JsonMap, key: &str) -> Option<i64> {
    match request.get(key) {
        Some(Json::Number(number)) => number.as_i64(),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_)) => {
            None
        }
    }
}

fn bucket_integer(request: &JsonMap, bucket: &str, key: &str) -> Option<i64> {
    let Some(Json::Object(fields)) = request.get(bucket) else {
        return None;
    };
    integer(fields, key)
}

pub(super) struct Tables {
    catalog: ModelCatalog,
    names: BTreeSet<String>,
    custom_providers: BTreeSet<String>,
    environment: BTreeMap<String, String>,
    registry: JSONProviderRegistry,
}

impl Tables {
    pub fn load() -> Self {
        Self {
            catalog: ModelCatalog::parse(CATALOG.as_bytes(), UnknownFields::Reject).unwrap(),
            names: BTreeSet::new(),
            custom_providers: BTreeSet::new(),
            environment: BTreeMap::new(),
            registry: JSONProviderRegistry::load(),
        }
    }

    pub fn provider_names(&self) -> ProviderNames<'_> {
        ProviderNames {
            catalog: &self.catalog,
            known_model_names: &self.names,
            custom_providers: &self.custom_providers,
            environment: &self.environment,
            registry: &self.registry,
        }
    }
}

pub(super) struct Harness {
    pub tables: Tables,
    pub settings: Settings,
    pub plan: TimeoutPlan,
    pub policies: RetryPolicies,
    pub router_num_retries: i64,
}

impl Harness {
    pub fn new(
        chains: Vec<FallbackChainEntry>,
        max_fallbacks: i64,
        router_num_retries: i64,
    ) -> Self {
        let started = tokio::time::Instant::now();
        Self {
            tables: Tables::load(),
            settings: Settings {
                fallbacks: chains,
                context_window_fallbacks: Vec::new(),
                content_policy_fallbacks: Vec::new(),
                max_fallbacks,
            },
            plan: TimeoutPlan {
                deadline: started
                    .into_std()
                    .checked_add(std::time::Duration::from_secs(600))
                    .unwrap(),
                attempt: Seconds(600.0_f64),
                stream: None,
                cancellation: CancellationToken::new(),
            },
            policies: RetryPolicies::default(),
            router_num_retries,
        }
    }
}

pub(super) struct Services<'services> {
    pub access: Option<&'services dyn FallbackAccessCheck>,
    pub budget: Option<&'services dyn FallbackBudgetCheck>,
    pub observers: &'services [Arc<dyn FallbackObserver>],
}

impl Default for Services<'_> {
    fn default() -> Self {
        Self {
            access: None,
            budget: None,
            observers: &[],
        }
    }
}

pub(super) struct Driver<'driver, S, D, R> {
    pub source: &'driver mut S,
    pub resolver: &'driver mut D,
    pub random: &'driver mut R,
}

// The ordinary chain resolver B399's common_utils stands in for: lookup groups, then the configured chain.
pub(super) struct Ordinary {
    pub chains: Vec<FallbackChainEntry>,
}

#[async_trait]
impl FallbackSuccessors for Ordinary {
    async fn fallback_after_failure<S, R>(
        &mut self,
        source: &mut S,
        walk: &mut Walk<'_, '_>,
        failed: FailedHop<'_>,
        random: &mut R,
    ) -> Result<Response, FallbackError>
    where
        S: HopSource + Send,
        R: Rng + Send,
    {
        let state = metadata::request_metadata(failed.request);
        let group = failed.group.clone();
        let lookup = fallback_lookup_groups(&state, group.as_deref());
        let Some(found) = resolve_for_lookup_groups(&self.chains, &lookup, walk.run.names) else {
            return Err(failed.error);
        };
        // the successor is about to be borrowed mutably, so the chain it walked is owned first
        let chain: Vec<FallbackTarget> = found.targets.into_iter().cloned().collect();
        let targets: Vec<&FallbackTarget> = chain.iter().collect();
        let hop = ChainHop {
            failed,
            chain: &targets,
        };
        run_async_fallback(source, self, hop, walk, random).await
    }
}

pub(super) async fn drive<S, D, R>(
    harness: &Harness,
    driver: &mut Driver<'_, S, D, R>,
    request: &mut JsonMap,
    services: &Services<'_>,
) -> Result<Response, FallbackError>
where
    S: HopSource + Send,
    D: FallbackSuccessors,
    R: Rng + Send,
{
    let names = harness.tables.provider_names();
    let retry = RetrySettings {
        router_num_retries: harness.router_num_retries,
        policies: &harness.policies,
        backoff: BACKOFF,
        plan: &harness.plan,
    };
    let run = FallbackRun {
        settings: &harness.settings,
        names: &names,
        retry,
        access: services.access,
        budget: services.budget,
        observers: services.observers,
    };
    fallback_run(driver.source, driver.resolver, request, &run, driver.random).await
}

pub(super) fn resolver(chains: Vec<FallbackChainEntry>) -> Ordinary {
    Ordinary { chains }
}

pub(super) fn request(model: &str) -> JsonMap {
    JsonMap::from([(String::from("model"), Json::Text(model.to_owned()))])
}

pub(super) fn with_metadata(model: &str, fields: &[(&str, Json)]) -> JsonMap {
    let mut request = request(model);
    request.insert(
        String::from("metadata"),
        Json::Object(
            fields
                .iter()
                .map(|(k, v)| ((*k).to_owned(), v.clone()))
                .collect(),
        ),
    );
    request
}

pub(super) fn script(steps: Vec<Step>) -> Scripted {
    Scripted {
        script: Script {
            steps: VecDeque::from(steps),
            calls: Vec::new(),
        },
    }
}

pub(super) fn fallback_errors(response: &Response) -> Vec<String> {
    let Response::Object(body) = response else {
        return Vec::new();
    };
    let Some(Json::Object(hidden)) = body.get("_hidden_params") else {
        return Vec::new();
    };
    let Some(Json::Object(headers)) = hidden.get("additional_headers") else {
        return Vec::new();
    };
    let Some(Json::Text(encoded)) = headers.get("x-litellm-fallback-errors") else {
        return Vec::new();
    };
    match serde_json::from_str::<Json>(encoded) {
        Ok(Json::List(items)) => items
            .iter()
            .filter_map(|item| match item {
                Json::Object(fields) => match fields.get("type") {
                    Some(Json::Text(kind)) => Some(kind.clone()),
                    None
                    | Some(
                        Json::Null
                        | Json::Bool(_)
                        | Json::Number(_)
                        | Json::List(_)
                        | Json::Object(_),
                    ) => None,
                },
                Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => {
                    None
                }
            })
            .collect(),
        Ok(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::Object(_))
        | Err(_) => Vec::new(),
    }
}

pub(super) fn header(response: &Response, name: &str) -> Option<Json> {
    let Response::Object(body) = response else {
        return None;
    };
    let Some(Json::Object(hidden)) = body.get("_hidden_params") else {
        return None;
    };
    let Some(Json::Object(headers)) = hidden.get("additional_headers") else {
        return None;
    };
    headers.get(name).cloned()
}
