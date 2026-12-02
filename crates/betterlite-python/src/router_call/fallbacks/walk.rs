use std::collections::BTreeSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use betterlite_config::sections::fallback_plans::chains::{FallbackTarget, target_model_group};
use betterlite_models::decisions::Json;
use betterlite_router::fallback_attempts::targets::{apply_target, stamp_hop_metadata};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::types::{
    AsyncAnswer, AsyncAttempt, FallbackRun, RouterError, SyncAnswer, SyncAttempt,
};

use super::{FallbackEngine, MAX_FALLBACKS, metadata_key};

mod generic;

// async_function_with_retries pops these before the provider call sees the request.
const CONTROL_KEYS: [&str; 7] = [
    "original_function",
    "original_generic_function",
    "fallbacks",
    "context_window_fallbacks",
    "content_policy_fallbacks",
    "model_group_retry_policy",
    "disable_fallbacks",
];

// One chain's state: the request it attempts, the run whose chains it follows, and the groups it visited.
pub(super) struct WalkState {
    pub(super) run: FallbackRun,
    pub(super) request: RequestMap,
    pub(super) request_retries: Option<i64>,
    pub(super) depth: usize,
    pub(super) attempted: BTreeSet<String>,
    pub(super) group: String,
}

impl WalkState {
    pub(super) fn new(run: FallbackRun, request: RequestMap, request_retries: Option<i64>) -> Self {
        Self {
            run,
            request,
            request_retries,
            depth: 0,
            attempted: BTreeSet::new(),
            group: String::new(),
        }
    }
}

pub(super) fn take_controls(request: &mut RequestMap) -> Result<Option<i64>, RouterError> {
    let retries = match request.shift_remove("num_retries") {
        None | Some(Json::Null) => None,
        Some(Json::Number(number)) => Some(number.as_i64().ok_or_else(integer_error)?),
        Some(Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_)) => {
            return Err(integer_error());
        }
    };
    for key in CONTROL_KEYS {
        request.shift_remove(key);
    }
    Ok(retries)
}

fn integer_error() -> RouterError {
    RouterError::from("the num_retries value must be an integer")
}

pub(super) fn group_of(request: &RequestMap) -> Result<String, RouterError> {
    let Some(Json::Text(model)) = request.get("model") else {
        return Err(RouterError::from("the model value must be a string"));
    };
    Ok(model.clone())
}

// One fallback hop: the target's kwargs over the failed request, then the depth stamp.
pub(super) fn hop_request(
    request: &RequestMap,
    target: &FallbackTarget,
    bucket_key: &str,
    original_group: &str,
    depth: usize,
) -> Result<RequestMap, RouterError> {
    let mut hop = request.clone();
    apply_target(&mut hop, target).map_err(|error| RouterError::from(error.class()))?;
    let hops = i64::try_from(depth).unwrap_or(i64::MAX).saturating_add(1);
    stamp_hop_metadata(&mut hop, bucket_key, original_group, hops)
        .map_err(|error| RouterError::from(error.class()))?;
    Ok(hop)
}

impl FallbackEngine {
    pub(super) fn walk_async<'walk>(
        &'walk self,
        mut state: WalkState,
        attempt: Arc<dyn AsyncAttempt>,
    ) -> Pin<Box<dyn Future<Output = Result<AsyncAnswer, RouterError>> + Send + 'walk>> {
        Box::pin(async move {
            if state.group.is_empty() {
                state.group = group_of(&state.request)?;
            }
            let outcome = self.attempt_async(&state, Arc::clone(&attempt)).await;
            let error = match outcome {
                Ok(answer) => return Ok(answer),
                Err(error) => error,
            };
            self.fallback_async(state, attempt, error).await
        })
    }

    async fn fallback_async(
        &self,
        state: WalkState,
        attempt: Arc<dyn AsyncAttempt>,
        error: RouterError,
    ) -> Result<AsyncAnswer, RouterError> {
        if state.depth >= MAX_FALLBACKS {
            return Err(error);
        }
        let Some(targets) = self.targets(&state.run, &state.group, &error.class)? else {
            return Err(error);
        };
        let bucket_key = metadata_key(&state.request);
        let mut last = error;
        for target in targets {
            let found = target_model_group(&target).to_owned();
            if found == state.group || state.attempted.contains(&found) {
                continue;
            }
            let hop = hop_request(
                &state.request,
                &target,
                bucket_key,
                &state.group,
                state.depth,
            )?;
            let mut next = walk_state(&state, hop, found);
            next.attempted.insert(next.group.clone());
            match self.walk_async(next, Arc::clone(&attempt)).await {
                Ok(answer) => return Ok(answer),
                Err(error) => last = error,
            }
        }
        Err(last)
    }

    async fn attempt_async(
        &self,
        state: &WalkState,
        attempt: Arc<dyn AsyncAttempt>,
    ) -> Result<AsyncAnswer, RouterError> {
        let mut last = match attempt.call(state.request.clone()).await {
            Ok(answer) => return Ok(answer),
            Err(error) => error,
        };
        let mut remaining =
            self.retry_count(&state.run, state.request_retries, &last.class, &state.group);
        let max = remaining;
        while remaining > 0 {
            self.sleep_before_retry(remaining, max).await;
            match attempt.call(state.request.clone()).await {
                Ok(answer) => return Ok(answer),
                Err(error) => {
                    remaining = remaining.saturating_sub(1);
                    if remaining > 0 && !self.retry_allowed(&state.run, &error.class, &state.group)
                    {
                        return Err(error);
                    }
                    last = error;
                }
            }
        }
        Err(last)
    }

    pub(super) fn walk_sync<'walk>(
        &'walk self,
        mut state: WalkState,
        attempt: Arc<dyn SyncAttempt>,
    ) -> Pin<Box<dyn Future<Output = Result<SyncAnswer, RouterError>> + Send + 'walk>> {
        Box::pin(async move {
            if state.group.is_empty() {
                state.group = group_of(&state.request)?;
            }
            let outcome = self.attempt_sync(&state, Arc::clone(&attempt)).await;
            let error = match outcome {
                Ok(answer) => return Ok(answer),
                Err(error) => error,
            };
            self.fallback_sync(state, attempt, error).await
        })
    }

    async fn fallback_sync(
        &self,
        state: WalkState,
        attempt: Arc<dyn SyncAttempt>,
        error: RouterError,
    ) -> Result<SyncAnswer, RouterError> {
        if state.depth >= MAX_FALLBACKS {
            return Err(error);
        }
        let Some(targets) = self.targets(&state.run, &state.group, &error.class)? else {
            return Err(error);
        };
        let bucket_key = metadata_key(&state.request);
        let mut last = error;
        for target in targets {
            let found = target_model_group(&target).to_owned();
            if found == state.group || state.attempted.contains(&found) {
                continue;
            }
            let hop = hop_request(
                &state.request,
                &target,
                bucket_key,
                &state.group,
                state.depth,
            )?;
            let mut next = walk_state(&state, hop, found);
            next.attempted.insert(next.group.clone());
            match self.walk_sync(next, Arc::clone(&attempt)).await {
                Ok(answer) => return Ok(answer),
                Err(error) => last = error,
            }
        }
        Err(last)
    }

    async fn attempt_sync(
        &self,
        state: &WalkState,
        attempt: Arc<dyn SyncAttempt>,
    ) -> Result<SyncAnswer, RouterError> {
        let mut last = match attempt.call(state.request.clone()).await {
            Ok(answer) => return Ok(answer),
            Err(error) => error,
        };
        let mut remaining =
            self.retry_count(&state.run, state.request_retries, &last.class, &state.group);
        let max = remaining;
        while remaining > 0 {
            self.sleep_before_retry(remaining, max).await;
            match attempt.call(state.request.clone()).await {
                Ok(answer) => return Ok(answer),
                Err(error) => {
                    remaining = remaining.saturating_sub(1);
                    if remaining > 0 && !self.retry_allowed(&state.run, &error.class, &state.group)
                    {
                        return Err(error);
                    }
                    last = error;
                }
            }
        }
        Err(last)
    }
}

// The next hop's state: same run and retry count, one level deeper, with the target group set.
fn walk_state(state: &WalkState, request: RequestMap, group: String) -> WalkState {
    WalkState {
        run: state.run.clone(),
        request,
        request_retries: state.request_retries,
        depth: state.depth.saturating_add(1),
        attempted: state.attempted.clone(),
        group,
    }
}
