use async_trait::async_trait;
use betterlite_config::sections::fallback_plans::chains::FallbackTarget;
use betterlite_models::decisions::Json;
use betterlite_router::fallback_attempts::engine::{
    AttemptState, ChainHop, FailedHop, FallbackSuccessors, Walk, attempts::run_async_fallback,
};
use betterlite_router::fallback_attempts::error::FallbackError;
use betterlite_router::fallback_attempts::hops::HopSource;
use betterlite_router::fallback_attempts::metadata::request_metadata;
use betterlite_router::fallback_plans::attempts::AttemptedTargets;
use betterlite_router::fallback_plans::groups::get_pre_routing_selection;
use betterlite_router::router_core::headers::Response;
use betterlite_router::router_predicates::JsonMap;
use betterlite_sdk::router_completion::ATTEMPTED_TARGETS;
use rand::Rng;

use super::{Next, Successors, weighted};

// attempted_targets: the keys this request already walked, which the next hop's content-policy gate reads
fn stamp_attempted(request: &mut JsonMap, walk: &Walk<'_, '_>, group: Option<&str>) {
    let mut keys = walk.state.attempted.keys.clone();
    let state = request_metadata(request);
    if let Some(failed) = get_pre_routing_selection(&state).or(group) {
        keys.insert(failed.to_owned());
    }
    let listed = keys.into_iter().map(Json::Text).collect();
    request.insert(String::from(ATTEMPTED_TARGETS), Json::List(listed));
}

// run_async_fallback owns the error. Keep the original failure available if the chain fails.
fn provider_hop<'hop>(original: &'hop mut FailedHop<'_>) -> Option<FailedHop<'hop>> {
    let FallbackError::Provider(failure) = &original.error else {
        return None;
    };
    Some(FailedHop {
        request: original.request,
        error: FallbackError::Provider(failure.clone()),
        group: original.group.clone(),
        depth: original.depth,
        max_fallbacks: original.max_fallbacks,
        include_fallback_errors: original.include_fallback_errors,
    })
}

struct Runner<'run, S, R> {
    source: &'run mut S,
    successors: &'run mut Successors,
    random: &'run mut R,
}

impl<S: HopSource + Send, R: Rng + Send> Runner<'_, S, R> {
    async fn run_chain(
        &mut self,
        walk: &mut Walk<'_, '_>,
        failed: FailedHop<'_>,
        targets: &[FallbackTarget],
    ) -> Result<Response, FallbackError> {
        stamp_attempted(failed.request, walk, failed.group.as_deref());
        let chain: Vec<&FallbackTarget> = targets.iter().collect();
        let hop = ChainHop {
            failed,
            chain: &chain,
        };
        run_async_fallback(self.source, self.successors, hop, walk, self.random).await
    }

    async fn weighted_retry(
        &mut self,
        walk: &mut Walk<'_, '_>,
        retry: FailedHop<'_>,
        targets: &[FallbackTarget],
    ) -> Result<Response, FallbackError> {
        // LiteLLM copies the weighted kwargs. Only an existing attempt set is shared with the caller.
        let mut fresh = AttemptState {
            tracked: walk.state.tracked,
            attempted: AttemptedTargets::default(),
        };
        let state = if matches!(retry.request.get(ATTEMPTED_TARGETS), Some(Json::List(_))) {
            &mut *walk.state
        } else {
            &mut fresh
        };
        let mut branch = Walk {
            state,
            run: walk.run,
        };
        self.run_chain(&mut branch, retry, targets).await
    }
}

#[async_trait]
impl FallbackSuccessors for Successors {
    async fn fallback_after_failure<S, R>(
        &mut self,
        source: &mut S,
        walk: &mut Walk<'_, '_>,
        mut failed: FailedHop<'_>,
        random: &mut R,
    ) -> Result<Response, FallbackError>
    where
        S: HopSource + Send,
        R: Rng + Send,
    {
        let attempt = self.begin_failure();
        let next = self.next(&mut failed, walk).await?;
        let mut runner = Runner {
            source,
            successors: self,
            random,
        };
        let targets = match next {
            Next::Stop => {
                runner.successors.returned = attempt;
                return Err(failed.error);
            }
            Next::Order(targets) => {
                runner.successors.returned = attempt;
                return runner.run_chain(walk, failed, &targets).await;
            }
            Next::Ordinary(targets) => targets,
            Next::Weighted(targets) => {
                let Some(retry) = provider_hop(&mut failed) else {
                    return Err(failed.error);
                };
                match runner.weighted_retry(walk, retry, &targets).await {
                    Err(error) if weighted::expected(&error) => {
                        weighted::ordinary(runner.successors, &failed, walk)
                    }
                    outcome => return outcome,
                }
            }
        };
        let Some(ordinary) = provider_hop(&mut failed) else {
            return runner.run_chain(walk, failed, &targets).await;
        };
        runner
            .run_chain(walk, ordinary, &targets)
            .await
            .map_err(|_last_failure| {
                runner.successors.returned = attempt;
                failed.error
            })
    }
}
