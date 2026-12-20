use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use betterlite_config::sections::fallback_plans::chains::{FallbackChainEntry, FallbackTarget};
use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use betterlite_router::fallback_attempts::hops::{FallbackAccessCheck, FallbackBudgetCheck};
use betterlite_router::fallback_attempts::metadata::{request_metadata, stamp_hop_metadata};
use betterlite_router::fallback_attempts::targets::{
    apply_target, target_model_group, update_kwargs_before_fallbacks,
};
use betterlite_router::fallback_plans::groups::{
    fallback_lookup_groups, fallbacks_disabled_for_request,
};
use betterlite_router::retry_policy::backoff::BackoffSettings;
use betterlite_router::retry_policy::eligibility::Availability;
use betterlite_router::retry_policy::policy::RetryPolicies;
use betterlite_router::router_core::error::RoutingError;
use betterlite_router::routing_retries::attempt::{
    AttemptDispatch, AttemptFailure, AttemptRequest, ProviderFailure,
};
use betterlite_router::routing_retries::error::RetryError;
use betterlite_router::routing_retries::run::{RetryRun, run as run_retries};
use betterlite_router::routing_timeouts::plan::{
    DeploymentTimeouts, RequestTimeouts, RouterTimeouts, TimeoutPlan,
};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::ports::FallbackRuns;
use betterlite_sdk::router_completion::types::{
    AsyncAnswer, AsyncAttempt, FallbackRun, RouterError, SyncAnswer, SyncAttempt,
};
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng as _};

use super::errors::{RETRY_SKIPPED, current, err, integer_field, metadata_key, request_model};
use crate::proxy_router::router::ProxyRouter;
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
    source: Arc<dyn RouterSource>,
    config: Arc<FallbacksConfig>,
}

#[derive(Clone)]
enum AttemptKind {
    Async(Arc<dyn AsyncAttempt>),
    Sync(Arc<dyn SyncAttempt>),
}

enum Answer {
    Async(AsyncAnswer),
    Sync(SyncAnswer),
}

enum FailureKind {
    ContextWindow,
    ContentPolicy,
    Ordinary,
}

struct HopDispatch {
    kind: AttemptKind,
    group: String,
    base: RequestMap,
    availability: Availability,
}

type Chains = (
    Vec<FallbackChainEntry>,
    Vec<FallbackChainEntry>,
    Vec<FallbackChainEntry>,
);

#[async_trait]
impl AttemptDispatch for HopDispatch {
    type Response = Answer;

    async fn attempt<R>(
        &mut self,
        request: AttemptRequest<'_>,
        _random: &mut R,
    ) -> Result<Answer, AttemptFailure>
    where
        R: Rng + Send,
    {
        let mut attempts = self.base.clone();
        if request.skipped_deployment_ids.is_empty() {
            attempts.shift_remove(RETRY_SKIPPED);
        } else {
            let skipped = request
                .skipped_deployment_ids
                .iter()
                .cloned()
                .map(Json::Text)
                .collect();
            attempts.insert(RETRY_SKIPPED.to_owned(), Json::List(skipped));
        }
        match &self.kind {
            AttemptKind::Async(attempt) => match attempt.call(attempts).await {
                Ok(answer) => Ok(Answer::Async(answer)),
                Err(error) => Err(AttemptFailure::Provider(Box::new(provider_failure(error)))),
            },
            AttemptKind::Sync(attempt) => match attempt.call(attempts).await {
                Ok(answer) => Ok(Answer::Sync(answer)),
                Err(error) => Err(AttemptFailure::Provider(Box::new(provider_failure(error)))),
            },
        }
    }

    async fn availability(&mut self) -> Result<Availability, RoutingError> {
        Ok(self.availability)
    }

    fn mock_rate_limit(&mut self, _model_group: &str) -> Result<(), ErrorClass> {
        let _group = &self.group;
        Ok(())
    }
}

fn provider_failure(error: RouterError) -> ProviderFailure {
    ProviderFailure {
        error: error.class,
        deployment_id: error.failed_deployment_id,
        deployment_num_retries: error
            .num_retries
            .and_then(|count| u32::try_from(count).ok()),
        retry_after: None,
    }
}

fn retry_error(error: RetryError) -> RouterError {
    match error {
        RetryError::Provider(class) => RouterError::from(*class),
        RetryError::Routing(routing) => RouterError::from(routing.to_string()),
        RetryError::Timeout(timeout) => RouterError::from(timeout.to_string()),
        RetryError::Backoff { seconds, source } => err(format!(
            "the retry backoff of {seconds} seconds failed: {source}"
        )),
    }
}

fn failure_kind(error: &RouterError) -> FailureKind {
    if matches!(error.class, ErrorClass::ContextWindowExceeded(_)) {
        FailureKind::ContextWindow
    } else if matches!(error.class, ErrorClass::ContentPolicyViolation(_)) {
        FailureKind::ContentPolicy
    } else {
        FailureKind::Ordinary
    }
}

fn parse_chain(value: &Json) -> Vec<FallbackChainEntry> {
    if matches!(value, Json::Null) {
        return Vec::new();
    }
    let Ok(text) = serde_json::to_string(value) else {
        return Vec::new();
    };
    if let Ok(entries) = serde_json::from_str::<Vec<FallbackChainEntry>>(&text) {
        return entries;
    }
    serde_json::from_str::<FallbackChainEntry>(&text)
        .map(|entry| vec![entry])
        .unwrap_or_default()
}

fn find_targets<'chain>(
    chain: &'chain [FallbackChainEntry],
    groups: &[&str],
) -> Option<Vec<&'chain FallbackTarget>> {
    let mut generic: Option<Vec<&'chain FallbackTarget>> = None;
    for group in groups {
        for entry in chain {
            match entry {
                FallbackChainEntry::Group(map) => {
                    let Some((name, targets)) = map.iter().next() else {
                        continue;
                    };
                    if name == group {
                        return Some(targets.iter().collect());
                    }
                    if name == "*" && generic.is_none() {
                        generic = Some(targets.iter().collect());
                    }
                }
                FallbackChainEntry::Target(target) => return Some(vec![target]),
            }
        }
    }
    generic
}

fn chain_count(chain: &[FallbackChainEntry], groups: &[&str]) -> Option<usize> {
    if chain.is_empty() {
        None
    } else {
        find_targets(chain, groups).map(|targets| targets.len())
    }
}

impl FallbacksAdapter {
    #[must_use]
    pub fn new(source: Arc<dyn RouterSource>, config: Arc<FallbacksConfig>) -> Self {
        Self { source, config }
    }

    fn availability(
        router: &ProxyRouter,
        group: &str,
        chains: &Chains,
        request: &RequestMap,
    ) -> Availability {
        let snapshot = router.catalog_snapshot();
        let count = snapshot.name_index.get(group).map_or(0, Vec::len);
        let metadata = request_metadata(request);
        let groups = fallback_lookup_groups(&metadata, Some(group));
        Availability {
            healthy_deployments: count,
            all_deployments: count,
            context_window_fallbacks: chain_count(&chains.1, &groups),
            content_policy_fallbacks: chain_count(&chains.2, &groups),
            regular_fallbacks: chain_count(&chains.0, &groups),
        }
    }

    async fn hop(
        &self,
        router: &Arc<ProxyRouter>,
        group: &str,
        base: &RequestMap,
        kind: &AttemptKind,
        chains: &Chains,
    ) -> Result<Answer, RouterError> {
        let plan = TimeoutPlan::new(
            Instant::now(),
            &self.config.timeouts,
            &RequestTimeouts::default(),
            &DeploymentTimeouts::default(),
        )
        .map_err(err)?;
        let availability = Self::availability(router, group, chains, base);
        let mut dispatch = HopDispatch {
            kind: kind.clone(),
            group: group.to_owned(),
            base: base.clone(),
            availability,
        };
        let retry_run = RetryRun {
            model_group: group,
            model_group_size: availability.all_deployments,
            request_num_retries: integer_field(base, "num_retries"),
            router_num_retries: self.config.num_retries,
            policies: &self.config.policies,
            backoff: self.config.backoff,
            plan: &plan,
        };
        let mut random = StdRng::from_os_rng();
        let retried = run_retries(&mut dispatch, &retry_run, &mut random).await;
        retried.outcome.map_err(retry_error)
    }

    async fn target_allowed(&self, target: &str, request: &RequestMap) -> bool {
        if let Some(access) = &self.config.access
            && !access.authorized(target, request).await
        {
            return false;
        }
        if let Some(budget) = &self.config.budget
            && !budget.within_budget(target, request).await
        {
            return false;
        }
        true
    }

    async fn next_target<'chain>(
        &self,
        failure: &RouterError,
        chains: &'chain Chains,
        current: &RequestMap,
        group: &str,
        attempted: &[String],
    ) -> Option<&'chain FallbackTarget> {
        let selected = match failure_kind(failure) {
            FailureKind::ContextWindow => &chains.1,
            FailureKind::ContentPolicy => &chains.2,
            FailureKind::Ordinary => &chains.0,
        };
        let metadata = request_metadata(current);
        let lookup = fallback_lookup_groups(&metadata, Some(group));
        let targets = find_targets(selected, &lookup)?;
        for target in targets {
            let target_group = target_model_group(target);
            if attempted.iter().any(|seen| seen == target_group) {
                continue;
            }
            if self.target_allowed(target_group, current).await {
                return Some(target);
            }
        }
        None
    }

    async fn execute(&self, run: FallbackRun, kind: AttemptKind) -> Result<Answer, RouterError> {
        let router = current(self.source.as_ref())?;
        let FallbackRun {
            request,
            fallbacks,
            context_window_fallbacks,
            content_policy_fallbacks,
            ..
        } = run;
        let disabled = fallbacks_disabled_for_request(
            &request_metadata(&request),
            matches!(request.get("disable_fallbacks"), Some(Json::Bool(true))),
        );
        let chains = (
            parse_chain(&fallbacks),
            parse_chain(&context_window_fallbacks),
            parse_chain(&content_policy_fallbacks),
        );
        let mut current = request.clone();
        let original_group = request_model(&request)?;
        let mut group = original_group.clone();
        let metadata_key = metadata_key(&request);
        let mut attempted = vec![group.clone()];
        let mut depth = 0_i64;
        loop {
            let failure = match self.hop(&router, &group, &current, &kind, &chains).await {
                Ok(answer) => return Ok(answer),
                Err(error) => error,
            };
            if disabled || depth >= self.config.max_fallbacks {
                return Err(failure);
            }
            let Some(target) = self
                .next_target(&failure, &chains, &current, &group, &attempted)
                .await
            else {
                return Err(failure);
            };
            let next_group = target_model_group(target).to_owned();
            apply_target(&mut current, target).map_err(err)?;
            depth = depth.saturating_add(1);
            let _stamped = stamp_hop_metadata(&mut current, metadata_key, &original_group, depth);
            attempted.push(next_group.clone());
            group = next_group;
        }
    }
}

#[async_trait]
impl FallbackRuns for FallbacksAdapter {
    fn update(&self, model: &str, request: &mut RequestMap) -> Result<(), RouterError> {
        let router = current(self.source.as_ref())?;
        update_kwargs_before_fallbacks(request, model, &router.aliases, metadata_key(request))
            .map_err(err)
    }

    async fn run(
        &self,
        run: Box<FallbackRun>,
        attempt: Arc<dyn AsyncAttempt>,
    ) -> Result<AsyncAnswer, RouterError> {
        let answer = self.execute(*run, AttemptKind::Async(attempt)).await?;
        if let Answer::Async(answer) = answer {
            Ok(answer)
        } else {
            Err(RouterError::from(
                "the asynchronous fallback walk returned a synchronous answer",
            ))
        }
    }

    async fn run_sync(
        &self,
        run: Box<FallbackRun>,
        attempt: Arc<dyn SyncAttempt>,
    ) -> Result<SyncAnswer, RouterError> {
        let answer = self.execute(*run, AttemptKind::Sync(attempt)).await?;
        if let Answer::Sync(answer) = answer {
            Ok(answer)
        } else {
            Err(RouterError::from(
                "the synchronous fallback walk returned an asynchronous answer",
            ))
        }
    }
}
