use std::mem;
use std::sync::PoisonError;

use async_trait::async_trait;
use betterlite_config::sections::fallback_plans::chains::FallbackTarget;
use betterlite_models::decisions::Json;
use betterlite_router::fallback_attempts::engine::{
    AttemptState, ChainHop, FailedHop, FallbackSuccessors, Walk, attempts::run_async_fallback,
};
use betterlite_router::fallback_attempts::error::FallbackError;
use betterlite_router::fallback_attempts::hops::HopSource;
use betterlite_router::fallback_plans::attempts::AttemptedTargets;
use betterlite_router::router_core::headers::Response;
use betterlite_sdk::router_completion::ATTEMPTED_TARGETS;
use betterlite_sdk::router_completion::types::RouterError;
use rand::Rng;

use super::{Next, Ordered, Successors, weighted};
use crate::call_ports::fallbacks::WalkErrors;
use crate::completion_ports::fallback_helpers::retain_failure;

// A weighted retry may return its own error or resume the original failure and its provider details.
fn take_failure(successors: &mut Successors) -> (WalkErrors, Option<RouterError>) {
    let mut errors = successors
        .errors
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    (mem::take(&mut *errors), successors.returned.take())
}

fn restore_failure(successors: &mut Successors, parent: Option<(WalkErrors, Option<RouterError>)>) {
    if let Some((errors, returned)) = parent {
        *successors
            .errors
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = errors;
        successors.returned = returned;
    }
}

fn select_failure(successors: &mut Successors, error: &FallbackError, retain: bool) -> bool {
    let pending = successors
        .source
        .pending
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
    let mut errors = successors
        .errors
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let was_retaining = errors.select(error, retain, None);
    if !was_retaining {
        successors.returned = pending;
    }
    was_retaining
}

// run_async_fallback owns the error. Keep the original failure available if the chain fails.
fn provider_hop<'hop>(
    original: &'hop mut FailedHop<'_>,
    chain: Vec<FallbackTarget>,
) -> Option<ChainHop<'hop, Vec<FallbackTarget>>> {
    let FallbackError::Provider(failure) = &original.error else {
        return None;
    };
    let failed = FailedHop {
        request: original.request,
        error: FallbackError::Provider(failure.clone()),
        group: original.group.clone(),
        depth: original.depth,
        max_fallbacks: original.max_fallbacks,
        include_fallback_errors: original.include_fallback_errors,
    };
    Some(ChainHop { failed, chain })
}

async fn retry_weighted<S, R>(
    successors: &mut Successors,
    source: &mut S,
    walk: &mut Walk<'_, '_>,
    hop: ChainHop<'_, Vec<FallbackTarget>>,
    random: &mut R,
) -> Result<Response, FallbackError>
where
    S: HopSource + Send,
    R: Rng + Send,
{
    // Only a fresh request gets a separate attempt set for its same-group retry.
    let mut fresh;
    let state = if walk.state.in_fallback
        || matches!(
            hop.failed.request.get(ATTEMPTED_TARGETS),
            Some(Json::List(_))
        ) {
        &mut *walk.state
    } else {
        fresh = AttemptState {
            tracked: walk.state.tracked,
            attempted: AttemptedTargets::default(),
            attempted_field: walk.state.attempted_field,
            in_fallback: false,
        };
        &mut fresh
    };
    let mut branch = Walk {
        state,
        run: walk.run,
    };
    run_async_fallback(source, successors, hop, &mut branch, random).await
}

fn walk_targets<'hop>(
    ordered: &'hop [FallbackTarget],
    shared: &'hop [FallbackTarget],
) -> Box<dyn Iterator<Item = &'hop FallbackTarget> + Send + 'hop> {
    if ordered.is_empty() {
        return Box::new(shared.iter());
    }
    Box::new(ordered.iter().chain(shared.iter()))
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
        let decision = if failed.depth >= failed.max_fallbacks {
            Ok(Next::Stop)
        } else {
            self.next(&mut failed, walk).await
        };
        let retain = matches!(&decision, Ok(Next::Run(_) | Next::Weighted(..)));
        let was_retaining = select_failure(self, &failed.error, retain);
        let (ordered, shared) = match decision? {
            Next::Stop => return Err(failed.error),
            Next::Run(shared) => (Ordered::default(), shared),
            Next::Ordered(targets, shared) => (targets, shared),
            Next::Weighted(targets, exclusions) => {
                let Some(hop) = provider_hop(&mut failed, targets) else {
                    return Err(failed.error);
                };
                let parent = (!was_retaining).then(|| take_failure(self));
                match retry_weighted(self, source, walk, hop, random).await {
                    Err(error) if weighted::expected(&error) => {
                        exclusions.restore(failed.request);
                        restore_failure(self, parent);
                        (Ordered::default(), weighted::ordinary(self, &failed, walk))
                    }
                    outcome => return outcome,
                }
            }
        };
        let original = retain.then(|| retain_failure(&mut failed.error));
        let levels = ordered.targets.get(ordered.offset..).unwrap_or_default();
        let chain = walk_targets(levels, &shared);
        let hop = ChainHop { failed, chain };
        let result = run_async_fallback(source, self, hop, walk, random).await;
        WalkErrors::finish_chain(&self.errors, result, original, was_retaining)
    }
}
