use std::future::Future;
use std::sync::atomic::AtomicU64;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use betterlite_anthropic::cache_aware_routing::services::MinimumCacheTokens;
use betterlite_anthropic::cache_prediction_targets::plan_counting::ThinkingCacheSupport;
use betterlite_anthropic::cache_prediction_targets::target::{
    NativePredictionTarget, UnsupportedPredictionTarget, WireRequest,
};
use betterlite_anthropic::credentials::AnthropicSettings;
use betterlite_core::routes::CallType;
use betterlite_models::baseline_history::model::BaselineObservation;
use betterlite_models::baseline_history::usage::Usage;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::resolution::ResolutionContext;
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::sync::Semaphore;

use crate::deployment_identity::spec::DeploymentSpec;
use crate::routing_baselines::digest::canonical_sha256;

mod capture;
mod counting;

pub const MAX_COUNTS: usize = 4096;
pub const COUNT_TTL_SECONDS: f64 = 3_600.0;
pub const COUNT_TIMEOUT: Duration = Duration::from_secs(3);
pub const COUNT_SLOTS: usize = 8;
pub const MAX_SESSION_LENGTH: usize = 256;
const SCOPE_PREFIX: &str = "autorouter-baseline:v3:";

// time.time for the cache TTLs and observation windows, injected so no capture reads the wall clock.
pub trait Clock: Send + Sync {
    fn now(&self) -> f64;
}

// _count calls count_prompt_tokens with the target's own api_base, so each deployment counts at its endpoint.
pub trait TokenCounter: Sync {
    fn count(
        &self,
        model: &str,
        api_key: &SecretString,
        body: &Json,
        api_base: &str,
    ) -> impl Future<Output = Option<i64>> + Send;
}

// The router facts a capture reads: the deployment it routed to, and what that deployment is charged.
pub trait BaselineRouter: Send + Sync {
    fn deployment(&self, deployment_id: &str) -> Option<DeploymentSpec>;

    fn prices(
        &self,
        deployment_id: Option<&str>,
        model: &str,
    ) -> impl Future<Output = Option<JsonObject>> + Send;
}

// The router stamp a trusted routing decision left in the caller's metadata.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RouteStamp {
    pub router_name: String,
    pub baseline_model: String,
    pub baseline_deployment_id: String,
}

pub struct PreCallRequest<'request> {
    pub route: Option<&'request RouteStamp>,
    pub call_type: CallType,
    pub caller_hash: &'request str,
    pub metadata_session: Option<&'request str>,
    pub session_id: Option<&'request str>,
    pub call_session_id: Option<&'request str>,
    pub internal_call: bool,
    pub request_id: &'request str,
    pub started_at: f64,
}

// A bool on the completion event; the newtype keeps clippy::struct_excessive_bools off the event record
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CacheHit(pub bool);

// Everything a completed response tells the capture, read from the request's logging details.
pub struct CompletionEvent<'event> {
    pub status_code: u16,
    pub wire: WireRequest<'event>,
    pub body: &'event str,
    pub provider: &'event str,
    pub stream: bool,
    pub prompt_cache_response_complete: bool,
    pub cache_hit: CacheHit,
    pub completion_start_time: f64,
    pub usage: Option<&'event Usage>,
    pub router_model_id: Option<&'event str>,
}

#[derive(Clone, Debug)]
pub enum PredictionTarget {
    Native(NativePredictionTarget),
    Unsupported(UnsupportedPredictionTarget),
}

#[derive(Clone, Debug, PartialEq)]
pub struct CapturedObservation {
    pub scope: String,
    pub api_key_hash: String,
    pub session_id: String,
    pub router_name: String,
    pub baseline_model: String,
    pub model: String,
    pub prices: Option<JsonObject>,
    pub observation: BaselineObservation,
}

#[derive(Clone, Debug)]
pub struct BaselineContext {
    pub capture: CapturedObservation,
    pub target: PredictionTarget,
    pub baseline_deployment_id: String,
    pub invalidated: Option<String>,
    pub generation: u64,
}

// The per-request state LiteLLM keeps on its Logging object: the pending capture and the final observation.
#[derive(Debug, Default)]
pub struct BaselineLog {
    pub context: Option<BaselineContext>,
    pub observation: Option<CapturedObservation>,
}

pub struct Collector<C, R, T, S, M> {
    clock: C,
    router: R,
    counter: T,
    thinking: S,
    minimum: M,
    anthropic: AnthropicSettings,
    slots: Semaphore,
    counts: Mutex<IndexMap<String, (i64, f64)>>,
    generation: AtomicU64,
}

impl<C, R, T, S, M> Collector<C, R, T, S, M>
where
    C: Clock,
    R: BaselineRouter,
    T: TokenCounter,
    S: ThinkingCacheSupport,
    M: MinimumCacheTokens,
{
    #[must_use]
    pub fn new(clock: C, router: R, counter: T, thinking: S, minimum: M) -> Self {
        Self {
            clock,
            router,
            counter,
            thinking,
            minimum,
            anthropic: AnthropicSettings::default(),
            slots: Semaphore::new(COUNT_SLOTS),
            counts: Mutex::new(IndexMap::new()),
            generation: AtomicU64::new(0),
        }
    }

    #[must_use]
    pub fn with_anthropic(mut self, settings: AnthropicSettings) -> Self {
        self.anthropic = settings;
        self
    }

    #[must_use]
    pub fn counts_len(&self) -> usize {
        self.counts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    // async_pre_call_deployment_hook: attach a pending capture, or retire a retried attempt.
    pub async fn pre_call(
        &self,
        log: &mut BaselineLog,
        request: &PreCallRequest<'_>,
        resolution: &ResolutionContext<'_>,
    ) {
        if request.call_type != CallType::AnthropicMessages || request.internal_call {
            return;
        }
        if log.context.is_some() {
            self.invalidate(log, "retried_request");
            return;
        }
        log.context = capture::context(self, request, resolution).await;
    }

    // invalidate_baseline_cache: an attempt that can no longer be compared publishes an uncertain observation.
    pub fn invalidate(&self, log: &mut BaselineLog, reason: &str) {
        let Some(context) = &mut log.context else {
            return;
        };
        context.invalidated = Some(reason.to_owned());
        let available_at = context.capture.observation.started_at.max(self.clock.now());
        log.observation = Some(capture::uncertain(&context.capture, available_at, reason));
    }

    // finalize_baseline_cache: publish the observation a finished request proves, or retire the attempt.
    pub async fn finalize(&self, log: &mut BaselineLog, event: &CompletionEvent<'_>) {
        let Some(context) = log.context.clone() else {
            return;
        };
        match capture::capture(self, &context, event).await {
            Some(capture) => {
                let active = log
                    .context
                    .as_ref()
                    .is_some_and(|active| active.generation == context.generation);
                if active {
                    log.observation = Some(capture);
                }
            }
            None => self.invalidate(log, "observation_unavailable"),
        }
    }

    // _count: one memoized count per provider recipient and body, bounded in age and in size.
    #[must_use]
    pub async fn count(&self, target: &NativePredictionTarget, body: &Json) -> Option<i64> {
        let key = canonical_sha256(&Json::List(vec![
            Json::Text(target.model.clone()),
            Json::Text(target.api_key.expose_secret().to_owned()),
            Json::Text(target.api_base.clone()),
            body.clone(),
        ]));
        let now = self.clock.now();
        if let Some(tokens) = self.cached(&key, now) {
            return Some(tokens);
        }
        let permit = self.slots.acquire().await.ok()?;
        let counted = self
            .counter
            .count(&target.model, &target.api_key, body, &target.api_base)
            .await;
        drop(permit);
        let tokens = counted.filter(|value| *value >= 0)?;
        self.retain(&key, tokens, COUNT_TTL_SECONDS.mul_add(1.0, now), now);
        Some(tokens)
    }

    fn cached(&self, key: &str, now: f64) -> Option<i64> {
        let counts = self.counts.lock().ok()?;
        let (tokens, expires_at) = counts.get(key)?;
        (*expires_at > now).then_some(*tokens)
    }

    fn retain(&self, key: &str, tokens: i64, expires_at: f64, now: f64) {
        let Ok(mut counts) = self.counts.lock() else {
            return;
        };
        counts.retain(|existing, (_, deadline)| *deadline > now && existing != key);
        if counts.len() >= MAX_COUNTS {
            drop(counts.shift_remove_index(0));
        }
        counts.insert(key.to_owned(), (tokens, expires_at));
    }
}
