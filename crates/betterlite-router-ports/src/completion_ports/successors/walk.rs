use std::borrow::Cow;
use std::mem;
use std::sync::{Arc, PoisonError};

use async_trait::async_trait;
use betterlite_config::sections::fallback_plans::chains::{FallbackTarget, ParameterizedTarget};
use betterlite_config::sections::settings::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_router::fallback_attempts::engine::{
    AttemptState, ChainHop, FailedHop, FallbackSuccessors, TargetRef, Walk,
    attempts::run_async_fallback,
};
use betterlite_router::fallback_attempts::error::FallbackError;
use betterlite_router::fallback_attempts::hops::HopSource;
use betterlite_router::fallback_plans::attempts::AttemptedTargets;
use betterlite_router::router_core::headers::Response;
use betterlite_sdk::router_completion::ATTEMPTED_TARGETS;
use betterlite_sdk::router_completion::types::RouterError;
use indexmap::IndexMap;
use rand::Rng;

use super::{Next, Ordered, Successors, weighted};
use crate::call_ports::fallbacks::WalkErrors;
use crate::completion_ports::chains::OrderCache;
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

impl OrderCache {
    pub(crate) fn remaining(
        &mut self,
        group: &str,
        levels: &[Option<i64>],
        current: Option<i64>,
    ) -> Ordered {
        let mut orders: Vec<_> = levels.iter().flatten().copied().collect();
        orders.sort_unstable();
        orders.dedup();
        let [lowest, _, ..] = orders.as_slice() else {
            return Ordered::default();
        };
        let skip = current.unwrap_or(*lowest);
        let offset = orders.partition_point(|level| *level <= skip);
        let shared = if let Some(existing) = self.levels.get(orders.as_slice()) {
            Arc::clone(existing)
        } else {
            let added = Arc::<[i64]>::from(orders);
            self.levels.insert(Arc::clone(&added));
            added
        };
        Ordered {
            levels: shared,
            model: group.to_owned(),
            offset,
        }
    }
}

impl Ordered {
    pub(crate) fn targets(&self) -> impl Iterator<Item = FallbackTarget> {
        self.levels.iter().skip(self.offset).map(|level| {
            let order = (String::from("_target_order"), JsonValue::from(*level));
            FallbackTarget::Parameters(ParameterizedTarget {
                model: self.model.clone(),
                parameters: IndexMap::from([order]),
            })
        })
    }
}

struct HopTarget<'hop>(Cow<'hop, FallbackTarget>);

impl TargetRef for HopTarget<'_> {
    fn target(&self) -> &FallbackTarget {
        &self.0
    }
}

fn walk_targets<'hop>(
    ordered: &'hop Ordered,
    shared: &'hop [FallbackTarget],
) -> Box<dyn Iterator<Item = HopTarget<'hop>> + Send + 'hop> {
    let levels = ordered.targets().map(Cow::Owned);
    let external = shared.iter().map(Cow::Borrowed);
    Box::new(levels.chain(external).map(HopTarget))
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
        let chain = walk_targets(&ordered, &shared);
        let hop = ChainHop { failed, chain };
        let result = run_async_fallback(source, self, hop, walk, random).await;
        WalkErrors::finish_chain(&self.errors, result, original, was_retaining)
    }
}
