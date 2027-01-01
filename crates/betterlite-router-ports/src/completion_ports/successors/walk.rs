use std::mem;
use std::sync::PoisonError;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_config::sections::fallback_plans::chains::FallbackChainEntry;
use betterlite_config::sections::fallback_plans::chains::FallbackTarget;
use betterlite_models::decisions::Json;
use betterlite_router::fallback_attempts::engine::{
    AttemptState, ChainHop, FailedHop, FallbackSuccessors, Walk, attempts::run_async_fallback,
};
use betterlite_router::fallback_attempts::error::FallbackError;
use betterlite_router::fallback_attempts::hops::HopSource;
use betterlite_router::fallback_attempts::metadata::{
    MODEL_GROUP_KEY, request_metadata, write_metadata_state,
};
use betterlite_router::fallback_attempts::targets::{
    has_client_fallback_format, target_model_group,
};
use betterlite_router::fallback_plans::attempts::AttemptedTargets;
use betterlite_router::fallback_plans::chains::{
    Candidate, InvalidList, Pending, bind_target, decode_target, restore_chains,
};
use betterlite_router::fallback_plans::groups::record_pre_routing_selection;
use betterlite_router::router_core::headers::Response;
use betterlite_sdk::router_completion::ATTEMPTED_TARGETS;
use betterlite_sdk::router_completion::types::RouterError;
use rand::Rng;
use tokio::sync::OnceCell;

use super::{Next, Ordered, Successors, Targets, weighted};
use crate::call_ports::fallbacks::WalkErrors;
use crate::completion_ports::chains::{Cursor, Entries, Found};
use crate::completion_ports::error_classes::context;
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

fn take_pending(successors: &Successors, failed: &mut FailedHop<'_>) -> Option<RouterError> {
    let mut held = successors
        .source
        .pending
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let (pending, stamps) = (held.error.take(), mem::take(&mut held.stamps));
    drop(held);
    // Python's attempt stamps the metadata dict the walk's kwargs share, so the level's lookup reads the hop's pick and routed group
    let mut state = request_metadata(failed.request);
    if let Some(selected) = stamps.selection {
        record_pre_routing_selection(&mut state, &selected);
        write_metadata_state(failed.request, &state);
    }
    let bucket = if state.litellm_metadata.present {
        "litellm_metadata"
    } else {
        "metadata"
    };
    if let (Some(group), Some(Json::Object(fields))) =
        (stamps.model_group, failed.request.get_mut(bucket))
    {
        fields.insert(MODEL_GROUP_KEY.to_owned(), Json::Text(group));
    }
    // A retry exclusion alone cannot identify the failed deployment for failover or cooldown.
    if let (Some(attempt), FallbackError::Provider(failure)) = (&pending, &mut failed.error) {
        failure
            .deployment_id
            .clone_from(&attempt.failed_deployment_id);
    }
    pending
}

fn select_failure(
    successors: &mut Successors,
    error: &FallbackError,
    retain: bool,
    pending: Option<RouterError>,
) -> bool {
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

impl<'list> Found<'list> {
    fn lookup_error() -> FallbackError {
        let mut details = context("generator raised StopIteration".to_owned(), None, None);
        details.body_type = Some("RuntimeError".to_owned());
        let failure = RouterError::from(super::ErrorClass::Unclassified(Box::new(details)));
        FallbackError::Provider(Box::new(super::provider_failure(failure)))
    }

    pub(crate) fn parse(field: &'static str, value: &Json) -> Result<Entries, InvalidList> {
        if matches!(value, Json::Null) {
            return Ok(Entries::Absent);
        }
        let Json::List(items) = value else {
            return Err(InvalidList(Some(field)));
        };
        let direct = field == "fallbacks" && has_client_fallback_format(Some(items));
        let (mut keys, mut rows) = (Vec::new(), Vec::new());
        for item in items {
            if let (false, Json::Object(fields)) = (direct, item) {
                let (name, raw) = fields.first().unzip();
                let group = name.into_iter().map(|key| (key.clone(), Vec::new()));
                keys.push(FallbackChainEntry::Group(group.collect()));
                rows.push((raw.cloned(), OnceCell::new()));
            } else {
                let decoded = decode_target(item, field)?;
                // Mock errors print the lookup keys, so keep credentials only in the execution target.
                let model = target_model_group(&decoded.0).to_owned();
                keys.push(FallbackChainEntry::Target(FallbackTarget::Model(model)));
                rows.push((None, OnceCell::from(Targets::from([Ok(decoded)]))));
            }
        }
        let pending = Arc::from(rows);
        Ok(Entries::Present(Arc::from(keys), pending, field, direct))
    }

    pub(crate) fn selected(
        (raw, cell): &'list Pending,
        field: &'static str,
    ) -> Option<&'list Targets> {
        if cell.get().is_none() {
            let items = match raw {
                Some(Json::List(seq)) => seq.iter().map(|row| decode_target(row, field)).collect(),
                Some(_) | None => Targets::from([Err(InvalidList(raw.as_ref().map(|_| field)))]),
            };
            drop(cell.set(items));
        }
        cell.get()
    }
}

impl Cursor {
    pub(crate) fn advance(active: &Mutex<Self>, request: &mut super::JsonMap) -> Arc<Mutex<Self>> {
        let mut cursor = active.lock().unwrap_or_else(PoisonError::into_inner);
        let model = super::text(request, "model").unwrap_or_default();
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
    if let Some(InvalidList(Some(field))) = shared.iter().find_map(|item| item.as_ref().err()) {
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
    Ok(chain.take_while(move |_| !invalid.load(Ordering::Relaxed)))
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
        let pending = take_pending(self, &mut failed);
        let decision = self.next(&mut failed, walk).await;
        let retain = matches!(&decision, Ok(Next::Run(_) | Next::Weighted(..)));
        let was_retaining = select_failure(self, &failed.error, retain, pending);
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
        let prior = retain.then(|| retain_failure(&mut failed.error));
        let stop = Arc::clone(&self.nested.invalid);
        if matches!(&*shared, [Err(InvalidList(None))]) {
            let failure = Err(Found::lookup_error());
            return WalkErrors::finish_chain(&self.errors, failure, prior, was_retaining);
        }
        let chain = walk_targets(&ordered, &shared, Arc::clone(&active), stop)?;
        let outer = mem::replace(&mut self.nested.active, active);
        let hop = ChainHop { failed, chain };
        let result = run_async_fallback(source, self, hop, walk, random).await;
        self.nested.active = outer;
        let original = prior.filter(|_| !self.nested.invalid.load(Ordering::Relaxed));
        WalkErrors::finish_chain(&self.errors, result, original, was_retaining)
    }
}
