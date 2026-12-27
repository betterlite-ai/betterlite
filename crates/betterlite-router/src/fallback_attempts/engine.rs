use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::fallback_plans::Settings;
use betterlite_config::sections::fallback_plans::chains::{FallbackChainEntry, FallbackTarget};
use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use rand::Rng;

use crate::fallback_attempts::cooldown::FallbackCooldown;
use crate::fallback_attempts::error::FallbackError;
use crate::fallback_attempts::hops::{
    FallbackAccessCheck, FallbackBudgetCheck, HopRequest, HopSource, handler_name, request_integer,
};
use crate::fallback_attempts::metadata;
use crate::fallback_observations::headers::attach_fallback_headers;
use crate::fallback_observations::observer::FallbackObserver;
use crate::fallback_plans::attempts::AttemptedTargets;
use crate::fallback_plans::chains::ProviderNames;
use crate::fallback_plans::groups::{clear_pre_routing_selection, record_disable_fallbacks};
use crate::retry_policy::backoff::BackoffSettings;
use crate::retry_policy::policy::RetryPolicies;
use crate::router_core::headers::{Response, prepare_response, write_hidden_params};
use crate::router_predicates::JsonMap;
use crate::router_predicates::mock_testing::raise_mock_fallback_error;
use crate::routing_retries::attempt::ProviderFailure;
use crate::routing_retries::headers::install_retry_headers;
use crate::routing_retries::run::{Retried, RetryRun, run as retried};
use crate::routing_timeouts::plan::TimeoutPlan;

pub mod attempts;

#[derive(Clone, Copy)]
pub struct RetrySettings<'plan> {
    pub router_num_retries: i64,
    pub policies: &'plan RetryPolicies,
    pub backoff: BackoffSettings,
    pub plan: &'plan TimeoutPlan,
}

pub struct FallbackRun<'run> {
    pub settings: &'run Settings,
    pub names: &'run ProviderNames<'run>,
    pub retry: RetrySettings<'run>,
    pub access: Option<&'run dyn FallbackAccessCheck>,
    pub budget: Option<&'run dyn FallbackBudgetCheck>,
    // the authenticated key of the route, which both checks decide on for every hop
    pub caller: Option<&'run UserAPIKeyAuth>,
    pub observers: &'run [Arc<dyn FallbackObserver>],
    // cools each failed fallback target; None walks without the trigger
    pub cooldown: Option<&'run dyn FallbackCooldown>,
}

// The request-wide attempts, shared by every level of the walk the way LiteLLM shares attempted_targets.
#[derive(Default)]
pub struct AttemptState {
    pub attempted: AttemptedTargets,
    pub tracked: bool,
    pub attempted_field: Option<&'static str>,
    pub in_fallback: bool,
}

pub struct Walk<'walk, 'run> {
    pub state: &'walk mut AttemptState,
    pub run: &'walk FallbackRun<'run>,
}

// The failure a hop hands its successor owner: common_utils' arguments, minus the chain it resolves itself.
pub struct FailedHop<'request> {
    pub request: &'request mut JsonMap,
    pub error: FallbackError,
    pub group: Option<String>,
    pub depth: i64,
    pub max_fallbacks: i64,
    pub include_fallback_errors: bool,
}

pub struct ChainHop<'request, Targets> {
    pub failed: FailedHop<'request>,
    pub chain: Targets,
}

// A slice of target references and a chain of borrowed targets both feed the same walk.
pub trait TargetRef {
    fn target(&self) -> &FallbackTarget;
}
impl TargetRef for FallbackTarget {
    fn target(&self) -> &Self {
        self
    }
}
impl<T: TargetRef> TargetRef for &T {
    fn target(&self) -> &FallbackTarget {
        T::target(self)
    }
}

// Router.async_function_with_fallbacks_common_utils, which B399 owns: this seam is where it plugs in.
#[async_trait]
pub trait FallbackSuccessors: Send {
    async fn fallback_after_failure<S, R>(
        &mut self,
        source: &mut S,
        walk: &mut Walk<'_, '_>,
        failed: FailedHop<'_>,
        random: &mut R,
    ) -> Result<Response, FallbackError>
    where
        S: HopSource + Send,
        R: Rng + Send;
}

pub async fn run<S, D, R>(
    source: &mut S,
    successors: &mut D,
    request: &mut JsonMap,
    run: &FallbackRun<'_>,
    random: &mut R,
) -> Result<Response, FallbackError>
where
    S: HopSource + Send,
    D: FallbackSuccessors,
    R: Rng + Send,
{
    let mut state = AttemptState::default();
    let mut walk = Walk {
        state: &mut state,
        run,
    };
    async_function_with_fallbacks(source, successors, request, &mut walk, random).await
}

// Router.async_function_with_fallbacks: retry this hop, and hand a failure to the successor owner.
pub async fn async_function_with_fallbacks<S, D, R>(
    source: &mut S,
    successors: &mut D,
    request: &mut JsonMap,
    walk: &mut Walk<'_, '_>,
    random: &mut R,
) -> Result<Response, FallbackError>
where
    S: HopSource + Send,
    D: FallbackSuccessors,
    R: Rng + Send,
{
    let controls = begin_hop(request, walk)?;
    let mock = mock_fallback(request, controls.model_group.as_deref(), walk);
    let outcome = match mock {
        Ok(()) => attempt_hop(source, request, walk, random).await,
        Err(error) => Err(FallbackError::Provider(Box::new(ProviderFailure {
            error,
            deployment_id: None,
            deployment_num_retries: None,
            retry_after: None,
        }))),
    };
    let error = match outcome {
        Ok(response) => return Ok(attach_fallback_headers(response, 0_u32, None)),
        Err(error) => error,
    };
    let failed = FailedHop {
        request,
        error,
        group: controls.model_group,
        depth: controls.depth,
        max_fallbacks: controls.max_fallbacks,
        include_fallback_errors: controls.include_fallback_errors,
    };
    successors
        .fallback_after_failure(source, walk, failed, random)
        .await
}

struct HopControls {
    model_group: Option<String>,
    depth: i64,
    max_fallbacks: i64,
    include_fallback_errors: bool,
}

fn mock_fallback(
    request: &mut JsonMap,
    group: Option<&str>,
    walk: &Walk<'_, '_>,
) -> Result<(), ErrorClass> {
    let switches = [
        "mock_testing_fallbacks",
        "mock_testing_context_fallbacks",
        "mock_testing_content_policy_fallbacks",
    ];
    if !switches.iter().any(|key| request.contains_key(*key)) {
        return Ok(());
    }
    let settings = walk.run.settings;
    let chain = |key: &str, configured: &[FallbackChainEntry]| {
        request.get(key).cloned().unwrap_or_else(|| {
            serde_json::to_value(configured)
                .ok()
                .and_then(|value| serde_json::from_value::<Json>(value).ok())
                .unwrap_or_else(|| Json::List(Vec::new()))
        })
    };
    let fallbacks = chain("fallbacks", &settings.fallbacks);
    let source_context = &settings.context_window_fallbacks;
    let safety_config = &settings.content_policy_fallbacks;
    let window = chain("context_window_fallbacks", source_context);
    let policy = chain("content_policy_fallbacks", safety_config);
    raise_mock_fallback_error(
        request,
        group,
        Some(&fallbacks),
        Some(&window),
        Some(&policy),
    )
}

fn begin_hop(request: &mut JsonMap, walk: &mut Walk<'_, '_>) -> Result<HopControls, FallbackError> {
    let model_group = metadata::model_group(request)?;
    let metadata_key = metadata::router_metadata_key(handler_name(request, "original_function"));
    let mut state = metadata::request_metadata(request);
    clear_pre_routing_selection(&mut state);
    if !walk.state.tracked {
        metadata::initial_fallback_stamps(request, model_group.as_deref(), metadata_key);
        walk.state.tracked = true;
    }
    let raw_disable = matches!(
        request.shift_remove("disable_fallbacks"),
        Some(Json::Bool(true))
    );
    record_disable_fallbacks(&mut state, raw_disable);
    metadata::write_metadata_state(request, &state);
    Ok(HopControls {
        model_group,
        depth: request_integer(request, "fallback_depth")?.unwrap_or(0_i64),
        max_fallbacks: request_integer(request, "max_fallbacks")?
            .unwrap_or(walk.run.settings.max_fallbacks),
        include_fallback_errors: metadata::include_fallback_errors(request),
    })
}

fn dispatch_request(request: &JsonMap, state: &AttemptState) -> JsonMap {
    let mut materialized = request.clone();
    materialized.shift_remove("content_policy_fallbacks");
    if let Some(field) = state.attempted_field
        && state.in_fallback
    {
        // The policy gate adds the current model name, but cannot reconstruct a parameterized key.
        let current = request.get("model");
        let attempted = &state.attempted.keys;
        let keys = attempted
            .iter()
            .cloned()
            .map(Json::Text)
            .filter(|key| Some(key) != current)
            .collect();
        materialized.insert(String::from(field), Json::List(keys));
    }
    materialized
}

// async_function_with_retries for this hop: B017 runs the retries and its trail becomes the retry headers.
async fn attempt_hop<S, R>(
    source: &mut S,
    request: &JsonMap,
    walk: &Walk<'_, '_>,
    random: &mut R,
) -> Result<Response, FallbackError>
where
    S: HopSource + Send,
    R: Rng + Send,
{
    let retry = walk.run.retry;
    let model_group = metadata::model_group(request)?.unwrap_or_default();
    let hop = HopRequest {
        model_group,
        request: dispatch_request(request, walk.state),
    };
    let settings = RetryRun {
        model_group: &hop.model_group,
        model_group_size: source.model_group_size(&hop.model_group),
        request_num_retries: request_integer(request, "num_retries")?,
        router_num_retries: retry.router_num_retries,
        policies: retry.policies,
        backoff: retry.backoff,
        plan: retry.plan,
    };
    let mut dispatch = source.dispatch(&hop);
    let Retried { outcome, trail } = retried(&mut dispatch, &settings, random).await;
    match outcome {
        Ok(response) => {
            let Some(mut prepared) = prepare_response(response) else {
                return Ok(Response::Absent);
            };
            install_retry_headers(&mut prepared, &trail);
            Ok(write_hidden_params(prepared))
        }
        Err(error) => Err(FallbackError::from(error)),
    }
}
