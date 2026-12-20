use std::sync::{Arc, Mutex};
use std::time::Instant;

use async_trait::async_trait;
use betterlite_config::sections::fallback_plans::Settings;
use betterlite_router::fallback_attempts::engine::{self, FallbackRun as EngineRun, RetrySettings};
use betterlite_router::fallback_attempts::hops::{FallbackAccessCheck, FallbackBudgetCheck};
use betterlite_router::fallback_attempts::metadata::router_metadata_key;
use betterlite_router::fallback_attempts::targets::update_kwargs_before_fallbacks;
use betterlite_router::fallback_observations::observer::FallbackObserver;
use betterlite_router::retry_policy::backoff::BackoffSettings;
use betterlite_router::retry_policy::policy::RetryPolicies;
use betterlite_router::routing_timeouts::plan::{
    DeploymentTimeouts, RequestTimeouts, RouterTimeouts, TimeoutPlan,
};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::ports::FallbackRuns;
use betterlite_sdk::router_completion::types::{
    AsyncAnswer, AsyncAttempt, FallbackRun, RouterError, SyncAnswer, SyncAttempt,
};
use rand::SeedableRng as _;
use rand::rngs::StdRng;

use super::errors::text;
use super::fallback_helpers::{Answer, AttemptKind, Source, Successors};
use super::fallback_support::{
    NameTables, answer_from_response, fallback_error, into_async, into_sync, parse_chain,
};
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
}

pub struct FallbacksAdapter {
    pub source: Arc<dyn RouterSource>,
    pub config: Arc<FallbacksConfig>,
}

impl FallbacksAdapter {
    fn settings_for(&self, run: &FallbackRun) -> Settings {
        Settings {
            fallbacks: parse_chain(&run.fallbacks),
            context_window_fallbacks: parse_chain(&run.context_window_fallbacks),
            content_policy_fallbacks: parse_chain(&run.content_policy_fallbacks),
            max_fallbacks: self.config.max_fallbacks,
        }
    }

    fn timeout_plan(&self) -> Result<TimeoutPlan, RouterError> {
        TimeoutPlan::new(
            Instant::now(),
            &self.config.timeouts,
            &RequestTimeouts::default(),
            &DeploymentTimeouts::default(),
        )
        .map_err(|error| RouterError::from(error.to_string()))
    }

    fn retry_settings<'plan>(&'plan self, plan: &'plan TimeoutPlan) -> RetrySettings<'plan> {
        RetrySettings {
            router_num_retries: self.config.num_retries,
            policies: &self.config.policies,
            backoff: self.config.backoff,
            plan,
        }
    }

    async fn execute(&self, run: FallbackRun, kind: AttemptKind) -> Result<Answer, RouterError> {
        let router = self.source.current()?;
        let snapshot = router.catalog_snapshot();
        let settings = self.settings_for(&run);
        let plan = self.timeout_plan()?;
        let tables = NameTables::new(&snapshot);
        let names = tables.names();
        let retry = self.retry_settings(&plan);
        let observers: [Arc<dyn FallbackObserver>; 0] = [];
        let engine_run = EngineRun {
            settings: &settings,
            names: &names,
            retry,
            access: self.config.access.as_deref(),
            budget: self.config.budget.as_deref(),
            observers: &observers,
        };
        let mut source = Source {
            kind: kind.clone(),
            snapshot,
            stash: Mutex::new(None),
        };
        let mut successors = Successors;
        let mut request_map = run.request;
        let mut random = StdRng::from_os_rng();
        let response = engine::run(
            &mut source,
            &mut successors,
            &mut request_map,
            &engine_run,
            &mut random,
        )
        .await
        .map_err(fallback_error)?;
        answer_from_response(response, kind, &source.stash)
    }
}

#[async_trait]
impl FallbackRuns for FallbacksAdapter {
    fn update(&self, model: &str, request: &mut RequestMap) -> Result<(), RouterError> {
        let router = self.source.current()?;
        let key = router_metadata_key(text(request, "original_function"));
        update_kwargs_before_fallbacks(request, model, &router.aliases, key)
            .map_err(|error| RouterError::from(error.to_string()))
    }

    async fn run(
        &self,
        run: Box<FallbackRun>,
        attempt: Arc<dyn AsyncAttempt>,
    ) -> Result<AsyncAnswer, RouterError> {
        let answer = self.execute(*run, AttemptKind::Async(attempt)).await?;
        into_async(answer)
    }

    async fn run_sync(
        &self,
        run: Box<FallbackRun>,
        attempt: Arc<dyn SyncAttempt>,
    ) -> Result<SyncAnswer, RouterError> {
        self.execute(*run, AttemptKind::Sync(attempt))
            .await
            .and_then(into_sync)
    }
}
