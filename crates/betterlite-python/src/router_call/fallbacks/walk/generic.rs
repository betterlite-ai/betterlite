use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use betterlite_config::sections::fallback_plans::chains::target_model_group;
use betterlite_error::error::ErrorClass;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::GenericOutcome;
use betterlite_sdk::router_call_contract::error::{FailureCause, GenericError};
use betterlite_sdk::router_generic::ports::GenericAttempt;

use crate::router_call::fallbacks::{FallbackEngine, MAX_FALLBACKS, metadata_key};

use super::{WalkState, group_of, hop_request, walk_state};

impl FallbackEngine {
    pub(super) fn walk_generic<'walk>(
        &'walk self,
        mut state: WalkState,
        attempt: Arc<dyn GenericAttempt>,
    ) -> Pin<Box<dyn Future<Output = Result<GenericOutcome, GenericError>> + Send + 'walk>> {
        Box::pin(async move {
            if state.group.is_empty() {
                state.group = group_of(&state.request).map_err(class_error)?;
            }
            let outcome = self.attempt_generic(&state, Arc::clone(&attempt)).await;
            let error = match outcome {
                Ok(answer) => return Ok(answer),
                Err(error) => error,
            };
            let Some(class) = generic_class(&error) else {
                return Err(error);
            };
            if state.depth >= MAX_FALLBACKS {
                return Err(error);
            }
            let Some(targets) = self
                .targets(&state.run, &state.group, &class)
                .map_err(class_error)?
            else {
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
                )
                .map_err(class_error)?;
                let mut next = walk_state(&state, hop, found);
                next.attempted.insert(next.group.clone());
                match self.walk_generic(next, Arc::clone(&attempt)).await {
                    Ok(answer) => return Ok(answer),
                    Err(error) => last = error,
                }
            }
            Err(last)
        })
    }

    async fn attempt_generic(
        &self,
        state: &WalkState,
        attempt: Arc<dyn GenericAttempt>,
    ) -> Result<GenericOutcome, GenericError> {
        let mut last = match attempt.call(state.request.clone()).await {
            Ok(answer) => return Ok(answer),
            Err(error) => error,
        };
        let Some(class) = generic_class(&last) else {
            return Err(last);
        };
        let mut remaining =
            self.retry_count(&state.run, state.request_retries, &class, &state.group);
        let max = remaining;
        while remaining > 0 {
            self.sleep_before_retry(remaining, max).await;
            match attempt.call(state.request.clone()).await {
                Ok(answer) => return Ok(answer),
                Err(error) => {
                    remaining = remaining.saturating_sub(1);
                    if remaining > 0
                        && let Some(failure_class) = generic_class(&error)
                        && !self.retry_allowed(&state.run, &failure_class, &state.group)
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

fn class_error(error: betterlite_sdk::router_completion::types::RouterError) -> GenericError {
    GenericError::from(error.class)
}

// B10154's failure cause as the class the retry gate and the fallback chains read.
fn generic_class(error: &GenericError) -> Option<ErrorClass> {
    match error {
        GenericError::UnknownCallType(_call_type) => None,
        GenericError::Failed(failure) => Some(match &failure.cause {
            FailureCause::Class(class) | FailureCause::Messages { class, .. } => class.clone(),
            FailureCause::Passthrough(inner) => plain_error(&inner.to_string()),
            FailureCause::Argument { key, expected } => {
                plain_error(&format!("the {key} argument is not {expected}"))
            }
        }),
    }
}
