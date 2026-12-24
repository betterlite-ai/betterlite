use std::sync::{Arc, Mutex};
use std::time::Instant;

use async_trait::async_trait;
use betterlite_config::sections::fallback_plans::Settings;
use betterlite_router::fallback_attempts::engine::{
    self, AttemptState, FallbackRun as EngineRun, RetrySettings, Walk,
};
use betterlite_router::fallback_attempts::hops::{FallbackAccessCheck, FallbackBudgetCheck};
use betterlite_router::fallback_attempts::metadata::router_metadata_key;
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

impl FallbacksAdapter {
    fn settings_for(&self, chains: &ParsedChains) -> Settings {
        Settings {
            fallbacks: chains.fallbacks.clone().unwrap_or_default(),
            context_window_fallbacks: chains.context_window.clone().unwrap_or_default(),
            content_policy_fallbacks: chains.content_policy.clone().unwrap_or_default(),
            max_fallbacks: self.config.max_fallbacks,
            expose_router_debug_in_errors: false,
        }
    }

    fn timeout_plan(&self) -> Result<TimeoutPlan, RouterError> {
        TimeoutPlan::new(
            Instant::now(),
            &self.config.timeouts,
            &RequestTimeouts::default(),
            &DeploymentTimeouts::default(),
        )
        .map_err(|error| timeout_error(error.to_string(), error.status_code(), None, ""))
    }

    fn engine_run<'plan>(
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
            cooldown: None,
        }
    }

    async fn execute(
        &self,
        mut run: FallbackRun,
        kind: AttemptKind,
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
        let response = walk_hops(&mut source, &mut successors, &mut run.request, &engine_run)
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
) -> Result<Response, RouterError> {
    let carried = stamped_attempts(request, text(request, "model").unwrap_or_default());
    let mut state = AttemptState {
        tracked: carried.is_some(),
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
    engine::async_function_with_fallbacks(source, successors, request, &mut walk, &mut random)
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
        into_async(self.execute(*run, AttemptKind::Async(attempt)).await?)
    }

    async fn run_sync(
        &self,
        run: Box<FallbackRun>,
        attempt: Arc<dyn SyncAttempt>,
    ) -> Result<SyncAnswer, RouterError> {
        into_sync(self.execute(*run, AttemptKind::Sync(attempt)).await?)
    }
}
