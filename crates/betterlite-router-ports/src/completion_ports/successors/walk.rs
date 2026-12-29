use std::mem;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_config::sections::fallback_plans::chains::{FallbackTarget, ParameterizedTarget};
use betterlite_config::sections::settings::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_router::fallback_attempts::engine::{
    AttemptState, ChainHop, FailedHop, FallbackSuccessors, Walk, attempts::run_async_fallback,
};
use betterlite_router::fallback_attempts::error::FallbackError;
use betterlite_router::fallback_attempts::hops::HopSource;
use betterlite_router::fallback_plans::attempts::AttemptedTargets;
use betterlite_router::fallback_plans::chains::{
    Candidate, InvalidList, Pending, bind_target, decode_target, restore_chains,
};
use betterlite_router::router_core::headers::Response;
use betterlite_sdk::router_completion::ATTEMPTED_TARGETS;
use betterlite_sdk::router_completion::types::RouterError;
use indexmap::IndexMap;
use rand::Rng;

use super::{JsonMap, Next, Ordered, Successors, text, weighted};
use crate::call_ports::fallbacks::WalkErrors;
use crate::completion_ports::chains::{Cursor, Found};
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

impl Ordered {
    pub(crate) fn targets(&self) -> impl Iterator<Item = FallbackTarget> {
        self.levels.iter().skip(self.offset).map(|level| {
            let order = (String::from("_target_order"), JsonValue::from(*level));
            let parameters = IndexMap::from([order]);
            let model = self.model.clone();
            FallbackTarget::Parameters(ParameterizedTarget { model, parameters })
        })
    }
}

impl<'list> Found<'list> {
    pub(crate) fn selected((raw, cell): &'list Pending, field: &'static str) -> &'list [Candidate] {
        if cell.get().is_none() {
            let decode = |row| decode_target(row, field);
            let items = match raw {
                Some(Json::List(list)) => list.iter().map(decode).collect(),
                Some(_) => vec![Err(InvalidList::Targets(field))],
                None => vec![Err(InvalidList::Empty)],
            };
            drop(cell.set(items));
        }
        cell.get().map_or(&[], Vec::as_slice)
    }
}

impl Cursor {
    // Only attempted siblings update the model. Inherited names share storage with the parent.
    pub(crate) fn advance(active: &Mutex<Self>, request: &mut JsonMap) -> Arc<Mutex<Self>> {
        let mut cursor = active.lock().unwrap_or_else(PoisonError::into_inner);
        let model = text(request, "model").unwrap_or_default();
        if cursor.0.as_ref() != model {
            cursor.0 = Arc::from(model);
        }
        if let Some(Json::Object(mut original)) = cursor.1.take() {
            restore_chains(&mut original, request);
        }
        Arc::new(Mutex::new(Self(Arc::clone(&cursor.0), None)))
    }
}

fn walk_targets<'hop>(
    ordered: &'hop Ordered,
    shared: &'hop [Candidate],
    active: Arc<Mutex<Cursor>>,
    invalid: Arc<AtomicBool>,
) -> Result<impl Iterator<Item = FallbackTarget> + 'hop, FallbackError> {
    let error = shared.iter().find_map(|item| item.as_ref().err());
    if let Some(InvalidList::Targets(field)) = error {
        invalid.store(true, Ordering::Relaxed);
        return Err(FallbackError::InvalidField {
            field: (*field).to_owned(),
            expected: "a fallback target list",
        });
    }
    let external = shared.iter().flatten().map(move |item| {
        let mut cursor = active.lock().unwrap_or_else(PoisonError::into_inner);
        cursor.1 = Some(item.1.clone());
        bind_target(&item.0, &cursor.0)
    });
    let chain = ordered.targets().chain(external);
    Ok(chain.take_while(move |_| error.is_none() && !invalid.load(Ordering::Relaxed)))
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
        let active = Cursor::advance(&self.nested.active, failed.request);
        let decision = if failed.depth >= failed.max_fallbacks {
            Ok(Next::Stop)
        } else {
            self.next(&mut failed, walk).await
        };
        let invalid = matches!(decision, Err(FallbackError::InvalidField { .. }));
        self.nested.invalid.store(invalid, Ordering::Relaxed);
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
        let stop = Arc::clone(&self.nested.invalid);
        let chain = walk_targets(&ordered, &shared, Arc::clone(&active), stop)?;
        let outer = mem::replace(&mut self.nested.active, active);
        let hop = ChainHop { failed, chain };
        let result = run_async_fallback(source, self, hop, walk, random).await;
        self.nested.active = outer;
        if matches!(result, Err(FallbackError::InvalidField { .. })) {
            return result;
        }
        WalkErrors::finish_chain(&self.errors, result, original, was_retaining)
    }
}
