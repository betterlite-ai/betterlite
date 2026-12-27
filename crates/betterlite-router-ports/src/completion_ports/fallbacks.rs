use std::sync::{Arc, Mutex};
use std::time::Instant;

use async_trait::async_trait;
use betterlite_config::sections::fallback_plans::Settings;
use betterlite_error::error::ErrorClass;
use betterlite_router::fallback_attempts::engine::{
    AttemptState, FailedHop, FallbackRun as EngineRun, FallbackSuccessors as _, RetrySettings,
    Walk, async_function_with_fallbacks,
};
use betterlite_router::fallback_attempts::error::FallbackError;
use betterlite_router::fallback_attempts::hops::{
    FallbackAccessCheck, FallbackBudgetCheck, request_integer,
};
use betterlite_router::fallback_attempts::metadata::{
    include_fallback_errors, model_group, router_metadata_key,
};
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
use betterlite_sdk::router_completion::ports::FallbackRuns;
use betterlite_sdk::router_completion::types::{
    AsyncAnswer, AsyncAttempt, FallbackRun, RouterChains, RouterError, SyncAnswer, SyncAttempt,
};
use rand::SeedableRng as _;
use rand::rngs::{StdRng, SysRng};

use super::chains::ParsedChains;
use super::error_classes::timeout_error;
use super::errors::text;
use super::fallback_helpers::{Answer, AttemptKind, Source};
use super::fallback_support::{
    NameTables, answer_from_response, fallback_error, into_async, into_sync, provider_failure,
};
use super::routing_helpers::stamped_attempts;
use super::successors::Successors;
use crate::call_ports::chains::chain_json;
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

// common_utils' arguments for a hop that already failed, read from the request before the walk takes it
struct Resumed {
    error: FallbackError,
    group: Option<String>,
    depth: i64,
    max_fallbacks: i64,
    include_fallback_errors: bool,
}

impl FallbacksAdapter {
    // a mid-stream fallback enters common_utils with the hop's failure, so only the successors run and the failed hop is not retried
    pub async fn run_after_failure(
        &self,
        run: Box<FallbackRun>,
        attempt: Arc<dyn AsyncAttempt>,
        failure: ErrorClass,
    ) -> Result<AsyncAnswer, RouterError> {
        let request = &run.request;
        let integer = |key| request_integer(request, key).map_err(fallback_error);
        let resumed = Resumed {
            error: FallbackError::Provider(Box::new(provider_failure(RouterError::from(failure)))),
            group: model_group(request).map_err(fallback_error)?,
            depth: integer("fallback_depth")?.unwrap_or(0_i64),
            max_fallbacks: integer("max_fallbacks")?.unwrap_or(self.config.max_fallbacks),
            include_fallback_errors: include_fallback_errors(request),
        };
        into_async(
            self.execute(*run, AttemptKind::Async(attempt), Some(resumed))
                .await?,
        )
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
        let mut engine_run = self.engine_run(&settings, &names, retry);
        engine_run.caller = run.caller.as_deref();
        let mut source = Source {
            kind,
            snapshot: Arc::clone(&snapshot),
            stash: Mutex::new(None),
            pending: Arc::default(),
            router: Arc::clone(&router),
            services: Arc::clone(&self.config.services),
            chains: Arc::clone(&chains),
        };
        let enabled = applied
            .enable_weighted_failover
            .unwrap_or_else(|| self.config.services.weighted_failover());
        let mut next = Successors {
            pending: Arc::clone(&source.pending),
            returned: None,
            weighted: enabled.then(|| Arc::clone(&self.config.services)),
            chains,
            router,
            snapshot,
        };
        let request = &mut run.request;
        let walked = walk_hops(&mut source, &mut next, request, &engine_run, resumed);
        let response = walked.await?;
        answer_from_response(response, &source.kind, &source.stash)
    }
}

fn attempt_state(request: &RequestMap, resumed: bool) -> AttemptState {
    let carried = stamped_attempts(request, text(request, "model").unwrap_or_default());
    // run_async_fallback hands its targets attempted_targets, so a resumed walk's first target stamps no first-hop counters
    AttemptState {
        tracked: carried.is_some() || resumed,
        attempted: carried.unwrap_or_default(),
    }
}

// a mid-stream fallback re-enters with its hop's request, so the walk keeps the stamped targets and the first hop's metadata
async fn walk_hops(
    source: &mut Source,
    successors: &mut Successors,
    request: &mut RequestMap,
    engine_run: &EngineRun<'_>,
    resumed: Option<Resumed>,
) -> Result<Response, RouterError> {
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
        return async_function_with_fallbacks(source, successors, request, &mut walk, &mut random)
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
        .fallback_after_failure(source, &mut walk, failed, &mut random)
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

    async fn run(
        &self,
        run: Box<FallbackRun>,
        attempt: Arc<dyn AsyncAttempt>,
    ) -> Result<AsyncAnswer, RouterError> {
        into_async(
            self.execute(*run, AttemptKind::Async(attempt), None)
                .await?,
        )
    }

    async fn run_sync(
        &self,
        run: Box<FallbackRun>,
        attempt: Arc<dyn SyncAttempt>,
    ) -> Result<SyncAnswer, RouterError> {
        into_sync(self.execute(*run, AttemptKind::Sync(attempt), None).await?)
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
