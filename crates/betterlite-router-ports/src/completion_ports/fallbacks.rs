use std::sync::{Arc, Mutex};
use std::time::Instant;

use async_trait::async_trait;
use betterlite_config::sections::fallback_plans::Settings;
use betterlite_error::error::ErrorClass;
use betterlite_router::fallback_attempts::engine::{
    AttemptState, FailedHop, FallbackRun as EngineRun, FallbackSuccessors as _, RetrySettings,
    Walk, async_function_with_fallbacks,
};
use betterlite_router::fallback_attempts::hops::{FallbackAccessCheck, FallbackBudgetCheck};
use betterlite_router::fallback_attempts::metadata::router_metadata_key;
use betterlite_router::fallback_attempts::targets::update_kwargs_before_fallbacks;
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
use betterlite_sdk::router_completion::ports::FallbackRuns;
use betterlite_sdk::router_completion::types::{
    AsyncAnswer, AsyncAttempt, FallbackRun, RouterChains, RouterError, SyncAnswer, SyncAttempt,
};
use rand::SeedableRng as _;
use rand::rngs::{StdRng, SysRng};

use super::chains::ParsedChains;
use super::error_classes::timeout_error;
use super::errors::text;
use super::fallback_helpers::{Answer, AttemptKind, Resumed, Source, WalkSource};
use super::fallback_support::{
    NameTables, answer_from_response, fallback_error, into_async, into_sync,
};
use super::routing_helpers::stamped_attempts;
use super::successors::Successors;
use crate::call_ports::chains::chain_json;
use crate::call_ports::fallbacks::WalkErrors;
use crate::router_source::RouterSource;

// B310's retry and fallback walk settings, the access and budget gates, and the router timeouts.
pub struct FallbacksConfig {
    pub policies: RetryPolicies,
    pub num_retries: i64,
    pub backoff: BackoffSettings,
    pub timeouts: RouterTimeouts,
    pub max_fallbacks: i64,
    pub access: Option<Arc<dyn FallbackAccessCheck>>,
    pub budget: Option<Arc<dyn FallbackBudgetCheck>>,
    pub services: Arc<dyn RouteServices>,
}

pub struct FallbacksAdapter {
    pub source: Arc<dyn RouterSource>,
    pub config: Arc<FallbacksConfig>,
}

type BoxedRun = Box<FallbackRun>;
type WalkResult<T> = Result<T, RouterError>;

#[derive(Default)]
pub(crate) struct AsyncWalkOptions<'walk> {
    pub(crate) failure: Option<ErrorClass>,
    pub(crate) errors: Option<&'walk Mutex<WalkErrors>>,
}

impl FallbacksAdapter {
    pub(crate) async fn run_async(
        &self,
        run: BoxedRun,
        attempt: Arc<dyn AsyncAttempt>,
        options: AsyncWalkOptions<'_>,
    ) -> WalkResult<AsyncAnswer> {
        let resumed = options
            .failure
            .map(|class| Resumed::new(&run.request, class, self.config.max_fallbacks))
            .transpose()?;
        self.execute(*run, AttemptKind::Async(attempt), resumed, options.errors)
            .await
            .and_then(into_async)
    }

    fn settings_for(&self, chains: &ParsedChains) -> Settings {
        Settings {
            fallbacks: chains.fallbacks.clone().unwrap_or_default(),
            context_window_fallbacks: chains.context_window.clone().unwrap_or_default(),
            content_policy_fallbacks: chains.content_policy.clone().unwrap_or_default(),
            max_fallbacks: self.config.max_fallbacks,
            expose_router_debug_in_errors: false,
        }
    }

    pub(crate) fn timeout_plan(
        &self,
        applied: &AppliedSettings,
    ) -> Result<TimeoutPlan, RouterError> {
        TimeoutPlan::new(
            Instant::now(),
            &applied.router_timeouts(self.config.timeouts),
            &RequestTimeouts::default(),
            &DeploymentTimeouts::default(),
        )
        .map_err(|error| timeout_error(error.to_string(), error.status_code(), None, ""))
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
            observers: &[],
            cooldown: None,
        }
    }

    async fn execute(
        &self,
        mut run: FallbackRun,
        kind: AttemptKind,
        resumed: Option<Resumed>,
        errors: Option<&Mutex<WalkErrors>>,
    ) -> Result<Answer, RouterError> {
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
        let mut source = Source {
            kind,
            snapshot: Arc::clone(&snapshot),
            stash: Mutex::new(None),
            held: Mutex::default(),
            router: Arc::clone(&router),
            services: Arc::clone(&self.config.services),
            chains: Arc::clone(&chains),
        };
        let client_targets = chains
            .client_format
            .then(|| chains.client_targets())
            .unwrap_or_default();
        let client_chain: Vec<_> = client_targets.iter().collect();
        let mut next = Successors {
            chains,
            router,
            snapshot,
            errors,
            client_targets: &client_chain,
        };
        let walked = walk_hops(&mut source, &mut next, &mut run.request, &engine, resumed);
        let response = walked
            .await
            .map_err(|error| source.with_held_facts(error))?;
        answer_from_response(response, &source.kind, &source.stash)
    }
}

fn attempt_state(request: &mut RequestMap, resumed: bool) -> AttemptState {
    let carried = stamped_attempts(request, text(request, "model").unwrap_or_default());
    // Keep inherited inputs and fallback lists in one place until a hop actually dispatches.
    let deferred = [
        "fallbacks",
        "context_window_fallbacks",
        "content_policy_fallbacks",
        "messages",
        "input",
        ATTEMPTED_TARGETS,
    ]
    .into_iter()
    .filter_map(|key| {
        request
            .shift_remove(key)
            .map(|value| (key.to_owned(), value))
    })
    .collect();
    AttemptState {
        tracked: carried.is_some() || resumed,
        attempted: carried.unwrap_or_default(),
        deferred,
        attempted_field: Some(ATTEMPTED_TARGETS),
        current_target: None,
    }
}

// a mid-stream fallback re-enters with its hop's request, so the walk keeps the stamped targets and the first hop's metadata
async fn walk_hops(
    source: &mut Source,
    successors: &mut Successors<'_>,
    request: &mut RequestMap,
    engine_run: &EngineRun<'_>,
    resumed: Option<Resumed>,
) -> Result<Response, RouterError> {
    let mut dispatch = WalkSource {
        source,
        retain_facts: successors.errors.is_none(),
    };
    let mut state = attempt_state(request, resumed.is_some());
    let mut walk = Walk {
        state: &mut state,
        run: engine_run,
    };
    let mut random = StdRng::try_from_rng(&mut SysRng).map_err(|error| {
        RouterError::from(format!(
            "the router could not seed its random source: {error}"
        ))
    })?;
    let Some(known) = resumed else {
        return async_function_with_fallbacks(
            &mut dispatch,
            successors,
            request,
            &mut walk,
            &mut random,
        )
        .await
        .map_err(fallback_error);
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
        .fallback_after_failure(&mut dispatch, &mut walk, failed, &mut random)
        .await
        .map_err(fallback_error)
}

#[async_trait]
impl FallbackRuns for FallbacksAdapter {
    fn update(&self, model: &str, request: &mut RequestMap) -> Result<(), RouterError> {
        let router = self.source.current()?;
        let key = router_metadata_key(text(request, "original_function"));
        update_kwargs_before_fallbacks(request, model, &router.aliases, key).map_err(fallback_error)
    }

    async fn run(&self, run: BoxedRun, call: Arc<dyn AsyncAttempt>) -> WalkResult<AsyncAnswer> {
        self.run_async(run, call, AsyncWalkOptions::default()).await
    }

    async fn run_sync(&self, run: BoxedRun, call: Arc<dyn SyncAttempt>) -> WalkResult<SyncAnswer> {
        self.execute(*run, AttemptKind::Sync(call), None, None)
            .await
            .and_then(into_sync)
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
