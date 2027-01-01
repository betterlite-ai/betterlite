use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_config::sections::fallback_plans::Settings;
use betterlite_error::error::ErrorClass;
use betterlite_router::fallback_attempts::cooldown::FallbackCooldown;
use betterlite_router::fallback_attempts::engine::{
    AttemptState, FailedHop, FallbackRun as EngineRun, FallbackSuccessors as _, RetrySettings,
    Walk, async_function_with_fallbacks,
};
use betterlite_router::fallback_attempts::hops::{FallbackAccessCheck, FallbackBudgetCheck};
use betterlite_router::fallback_attempts::metadata::router_metadata_key;
use betterlite_router::fallback_attempts::targets::update_kwargs_before_fallbacks;
use betterlite_router::fallback_observations::observer::FallbackObserver;
use betterlite_router::fallback_plans::chains::ProviderNames;
use betterlite_router::retry_policy::backoff::BackoffSettings;
use betterlite_router::retry_policy::policy::RetryPolicies;
use betterlite_router::router_core::headers::Response;
use betterlite_router::router_core::services::RouteServices;
use betterlite_router::router_runtime_settings::applied::AppliedSettings;
use betterlite_router::routing_timeouts::plan::{
    DeploymentTimeouts, RequestTimeouts, RouterTimeouts, TimeoutPlan,
};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::ATTEMPTED_TARGETS;
use betterlite_sdk::router_completion::ports::{CompletionTimeouts, FallbackRuns};
use betterlite_sdk::router_completion::types::{
    AsyncAnswer, AsyncAttempt, FallbackRun, RouterChains, RouterError, SyncAnswer, SyncAttempt,
};
use rand::rngs::StdRng;

use super::chains::{Entries, ParsedChains};
use super::errors::text;
use super::fallback_helpers::{Answer, AttemptKind, Resumed, Source, WalkSource};
use super::fallback_support::{
    NameTables, answer_from_response, fallback_error, into_async, into_sync, routing_timeout,
};
use super::routing_helpers::stamped_attempts;
use super::stream_wrapper::walk_options;
use super::successors::Successors;
use crate::call_ports::chains::chain_json;
use crate::call_ports::fallbacks::WalkErrors;
use crate::router_source::{CallSource, RouterSource};

pub struct FallbacksConfig {
    pub calls: CallSource,
    pub policies: RetryPolicies,
    pub num_retries: i64,
    pub backoff: BackoffSettings,
    pub timeouts: RouterTimeouts,
    pub max_fallbacks: i64,
    pub access: Option<Arc<dyn FallbackAccessCheck>>,
    pub budget: Option<Arc<dyn FallbackBudgetCheck>>,
    pub services: Arc<dyn RouteServices>,
    pub observers: Vec<Arc<dyn FallbackObserver>>,
}

pub struct FallbacksAdapter {
    pub source: Arc<dyn RouterSource>,
    pub config: Arc<FallbacksConfig>,
}

pub(super) type BoxedRun = Box<FallbackRun>;
pub(super) type WalkResult<T> = Result<T, RouterError>;

#[derive(Default)]
pub(crate) struct AsyncWalkOptions {
    pub(crate) failure: Option<ErrorClass>,
    pub(crate) errors: Option<Arc<Mutex<WalkErrors>>>,
}

impl FallbacksAdapter {
    pub(crate) async fn run_async(
        &self,
        run: BoxedRun,
        attempt: Arc<dyn AsyncAttempt>,
        options: AsyncWalkOptions,
    ) -> WalkResult<AsyncAnswer> {
        self.execute(*run, AttemptKind::Async(attempt), options, None)
            .await
            .and_then(into_async)
    }

    fn settings_for(&self, chains: &ParsedChains) -> Settings {
        let owned = |entries: &Entries| entries.as_deref().unwrap_or_default().to_vec();
        Settings {
            fallbacks: owned(&chains.fallbacks),
            context_window_fallbacks: owned(&chains.context_window),
            content_policy_fallbacks: owned(&chains.content_policy),
            max_fallbacks: self.config.max_fallbacks,
            expose_router_debug_in_errors: false,
        }
    }

    pub(crate) fn timeout_plan(&self, applied: &AppliedSettings) -> WalkResult<TimeoutPlan> {
        TimeoutPlan::new(
            (self.config.calls.clock)().into_std(),
            &applied.router_timeouts(self.config.timeouts),
            &RequestTimeouts::default(),
            &DeploymentTimeouts::default(),
        )
        .map_err(routing_timeout)
    }

    // async_function_with_retries and _time_to_sleep_before_retry read num_retries and retry_after off the router on every call
    pub(crate) fn retry_settings<'plan>(
        &self,
        applied: &AppliedSettings,
        policies: &'plan RetryPolicies,
        plan: &'plan TimeoutPlan,
    ) -> RetrySettings<'plan> {
        RetrySettings {
            router_num_retries: applied.num_retries.unwrap_or(self.config.num_retries),
            policies,
            backoff: applied.backoff(self.config.backoff),
            plan,
        }
    }

    pub(crate) fn engine_run<'plan>(
        &'plan self,
        settings: &'plan Settings,
        names: &'plan ProviderNames<'plan>,
        retry: RetrySettings<'plan>,
    ) -> EngineRun<'plan> {
        EngineRun {
            settings,
            names,
            retry,
            access: self.config.access.as_deref(),
            budget: self.config.budget.as_deref(),
            caller: None,
            observers: &self.config.observers,
            cooldown: None,
        }
    }

    pub(super) async fn execute(
        &self,
        run: FallbackRun,
        kind: AttemptKind,
        options: AsyncWalkOptions,
        cooldown: Option<&dyn FallbackCooldown>,
    ) -> Result<Answer, RouterError> {
        let resumed = options
            .failure
            .map(|class| Resumed::new(&run.request, class, self.config.max_fallbacks))
            .transpose()?;
        let router = self.source.current()?;
        let snapshot = router.catalog_snapshot();
        let applied = router.applied_settings();
        let chains = Arc::new(ParsedChains::new(&run)?);
        let settings = self.settings_for(&chains);
        let plan = self.timeout_plan(&applied)?;
        let policies = applied.retry_policies(&self.config.policies);
        let tables = NameTables::new(&snapshot);
        let names = tables.names();
        let retry = self.retry_settings(&applied, &policies, &plan);
        let mut engine = self.engine_run(&settings, &names, retry);
        engine.caller = run.caller.as_deref();
        engine.cooldown = cooldown;
        let source = Arc::new(Source {
            kind,
            snapshot,
            stash: Mutex::new(None),
            pending: Arc::default(),
            router,
            services: Arc::clone(&self.config.services),
            chains,
        });
        let weighted = applied
            .enable_weighted_failover
            .unwrap_or_else(|| source.services.weighted_failover());
        let start = WalkStart {
            random: (self.config.calls.random)(),
            resumed,
        };
        let retain_facts = options.errors.is_none();
        let next = Successors::new(source, options.errors.unwrap_or_default(), weighted);
        execute_walk(next, run.request, &engine, start, retain_facts).await
    }
}

struct WalkStart {
    random: StdRng,
    resumed: Option<Resumed>,
}

fn execute_walk<'walk>(
    mut next: Successors,
    mut request: RequestMap,
    engine: &'walk EngineRun<'_>,
    start: WalkStart,
    retain_facts: bool,
) -> Pin<Box<dyn Future<Output = Result<Answer, RouterError>> + Send + 'walk>> {
    Box::pin(async move {
        let mut dispatch = WalkSource {
            source: Arc::clone(&next.source),
            retain_facts,
        };
        let response = walk_hops(&mut dispatch, &mut next, &mut request, engine, start).await?;
        answer_from_response(response, &next.source.kind, &next.source.stash)
    })
}

fn attempt_state(request: &RequestMap, resumed: bool) -> AttemptState {
    let carried = stamped_attempts(request, text(request, "model").unwrap_or_default());
    AttemptState {
        tracked: carried.is_some() || resumed,
        attempted: carried.unwrap_or_default(),
        attempted_field: Some(ATTEMPTED_TARGETS),
        in_fallback: false,
    }
}

// a mid-stream fallback re-enters with its hop's request, so the walk keeps the stamped targets and the first hop's metadata
async fn walk_hops(
    dispatch: &mut WalkSource<Arc<Source>>,
    successors: &mut Successors,
    request: &mut RequestMap,
    engine_run: &EngineRun<'_>,
    start: WalkStart,
) -> Result<Response, RouterError> {
    let mut random = start.random;
    let mut state = attempt_state(request, start.resumed.is_some());
    let mut walk = Walk {
        state: &mut state,
        run: engine_run,
    };
    let Some(known) = start.resumed else {
        let outcome =
            async_function_with_fallbacks(dispatch, successors, request, &mut walk, &mut random);
        return outcome
            .await
            .map_err(|error| successors.finish_failure(error));
    };
    let failed = FailedHop {
        request,
        error: known.error,
        group: known.group,
        depth: known.depth,
        max_fallbacks: known.max_fallbacks,
        include_fallback_errors: known.include_fallback_errors,
    };
    successors
        .fallback_after_failure(dispatch, &mut walk, failed, &mut random)
        .await
        .map_err(|error| successors.finish_failure(error))
}

#[async_trait]
impl FallbackRuns for FallbacksAdapter {
    fn update(&self, model: &str, request: &mut RequestMap) -> Result<(), RouterError> {
        let router = self.source.current()?;
        let key = router_metadata_key(text(request, "original_function"));
        update_kwargs_before_fallbacks(request, model, &router.indexes_snapshot().aliases, key)
            .map_err(fallback_error)
    }

    async fn run(&self, run: BoxedRun, attempt: Arc<dyn AsyncAttempt>) -> WalkResult<AsyncAnswer> {
        self.run_async(run, attempt, walk_options()).await
    }

    async fn run_sync(
        &self,
        run: BoxedRun,
        attempt: Arc<dyn SyncAttempt>,
    ) -> WalkResult<SyncAnswer> {
        let kind = AttemptKind::Sync(attempt);
        self.execute(*run, kind, AsyncWalkOptions::default(), None)
            .await
            .and_then(into_sync)
    }

    fn router_timeouts(&self) -> CompletionTimeouts {
        let current = self.source.current();
        let applied = current.map_or_else(|_| Arc::default(), |router| router.applied_settings());
        let live = applied.router_timeouts(self.config.timeouts);
        CompletionTimeouts {
            timeout: live.timeout.0,
            explicit_timeout: live.explicitly_set,
            stream_timeout: live.stream_timeout.map(|stream| stream.0),
            request_timeout: live.request_timeout.map(|request| request.0),
        }
    }

    // Router.fallbacks and context_window_fallbacks as update_settings left them; the walk itself reports a missing router
    fn router_chains(&self) -> RouterChains {
        let Ok(router) = self.source.current() else {
            return RouterChains::default();
        };
        let applied = router.applied_settings();
        RouterChains {
            fallbacks: applied.fallbacks.as_deref().map(chain_json),
            context_window_fallbacks: applied.context_window_fallbacks.as_deref().map(chain_json),
        }
    }
}
