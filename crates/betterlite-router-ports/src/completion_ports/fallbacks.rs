use std::sync::{Arc, Mutex};
use std::time::Instant;

use async_trait::async_trait;
use betterlite_config::sections::fallback_plans::Settings;
use betterlite_error::error::ErrorClass;
use betterlite_router::fallback_attempts::engine::{
    self, AttemptState, FailedHop, FallbackRun as EngineRun, FallbackSuccessors as _,
    RetrySettings, Walk,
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
use betterlite_router::routing_timeouts::plan::{
    DeploymentTimeouts, RequestTimeouts, RouterTimeouts, TimeoutPlan,
};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::ports::FallbackRuns;
use betterlite_sdk::router_completion::types::{
    AsyncAnswer, AsyncAttempt, FallbackRun, RouterError, SyncAnswer, SyncAttempt,
};
use rand::SeedableRng as _;
use rand::rngs::{StdRng, SysRng};

use super::chains::ParsedChains;
use super::error_classes::timeout_error;
use super::errors::text;
use super::fallback_helpers::{Answer, AttemptKind, Source};
use super::fallback_support::{
    NameTables, answer_from_response, fallback_error, into_async, into_sync,
};
use super::routing_helpers::stamped_attempts;
use super::successors::Successors;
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
            error: FallbackError::Provider(Box::new(failure)),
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

    pub(crate) fn timeout_plan(&self) -> Result<TimeoutPlan, RouterError> {
        TimeoutPlan::new(
            Instant::now(),
            &self.config.timeouts,
            &RequestTimeouts::default(),
            &DeploymentTimeouts::default(),
        )
        .map_err(|error| timeout_error(error.to_string(), error.status_code(), None, ""))
    }

    pub(crate) fn engine_run<'plan>(
        &'plan self,
        settings: &'plan Settings,
        names: &'plan ProviderNames<'plan>,
        plan: &'plan TimeoutPlan,
    ) -> EngineRun<'plan> {
        let retry = RetrySettings {
            router_num_retries: self.config.num_retries,
            policies: &self.config.policies,
            backoff: self.config.backoff,
            plan,
        };
        EngineRun {
            settings,
            names,
            retry,
            access: self.config.access.as_deref(),
            budget: self.config.budget.as_deref(),
            observers: &[],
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
        let chains = Arc::new(ParsedChains::new(&run)?);
        let settings = self.settings_for(&chains);
        let plan = self.timeout_plan()?;
        let tables = NameTables::new(&snapshot);
        let names = tables.names();
        let engine_run = self.engine_run(&settings, &names, &plan);
        let mut source = Source {
            kind,
            snapshot: Arc::clone(&snapshot),
            stash: Mutex::new(None),
            no_deployments: Mutex::new(Vec::new()),
            router: Arc::clone(&router),
            services: Arc::clone(&self.config.services),
            chains: Arc::clone(&chains),
        };
        let mut successors = Successors {
            chains,
            router,
            snapshot,
        };
        let walked = walk_hops(
            &mut source,
            &mut successors,
            &mut run.request,
            &engine_run,
            resumed,
        );
        let response = walked
            .await
            .map_err(|error| source.with_no_deployment(error))?;
        answer_from_response(response, &source.kind, &source.stash)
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
    let carried = stamped_attempts(request, text(request, "model").unwrap_or_default());
    // run_async_fallback hands its targets attempted_targets, so a resumed walk's first target stamps no first-hop counters
    let mut state = AttemptState {
        tracked: carried.is_some() || resumed.is_some(),
        attempted: carried.unwrap_or_default(),
    };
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
        return engine::async_function_with_fallbacks(
            source,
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
        .fallback_after_failure(source, &mut walk, failed, &mut random)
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
}
