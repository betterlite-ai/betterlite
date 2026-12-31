use betterlite_models::model_registration::JsonObject;

use super::RouterCompletionParts;
use super::support::{AttemptContext, initial_hidden_params, with_identity};
use super::types::AttemptScope;
use crate::call_setup::RequestMap;
use crate::call_setup::correlation::CallOutcome;
use crate::call_wrapper::error::CallError;
use crate::call_wrapper::metadata::{MetadataUpdate, update_answer};
use crate::call_wrapper::ports::CallTimes;
use crate::call_wrapper::target::CallTarget;

// the call types litellm.acompletion's and litellm.completion's @client wrapper hands update_response_metadata
pub(super) const ASYNC_CALL: &str = "acompletion";
pub(super) const SYNC_CALL: &str = "completion";

// what the target answered, the arguments it saw and the router clock's times around the call
pub(super) struct Answered {
    outcome: CallOutcome,
    call_type: &'static str,
    request: RequestMap,
    times: CallTimes,
}

// the router clock read right before and after the target call stands in for the wrapper's start and end
pub(super) async fn timed_call(
    parts: &RouterCompletionParts,
    target: &dyn CallTarget,
    call_type: &'static str,
    arguments: RequestMap,
    scope: &AttemptScope,
) -> Result<Answered, CallError> {
    let request = arguments.clone();
    let start = parts.clock.now();
    let (logging, caller) = (scope.logging.as_ref(), scope.caller.as_deref());
    let outcome = target.call_for(arguments, logging, caller).await?;
    let times = CallTimes {
        start,
        end: parts.clock.now(),
    };
    Ok(Answered {
        outcome,
        call_type,
        request,
        times,
    })
}

// B8630's model_id and api_base, then update_response_metadata on the answer's _hidden_params or the stream's takeover seed, with the attempt's logging handle
pub(super) async fn stamped(
    parts: &RouterCompletionParts,
    context: &AttemptContext,
    answered: Answered,
) -> (CallOutcome, JsonObject) {
    let mut hidden = initial_hidden_params(&context.deployment, parts.api_base.as_ref());
    let Answered {
        mut outcome,
        call_type,
        request,
        times,
    } = answered;
    let update = MetadataUpdate {
        logging: context.scope.logging.as_ref(),
        call_type,
        model: context.model_name.as_deref(),
        request: &request,
        times,
        answer: None,
    };
    let port = parts.metadata.as_ref();
    match &mut outcome {
        CallOutcome::Response(body) | CallOutcome::ResponsesStream(body) => {
            with_identity(body, hidden.clone());
            update_answer(port, body, update).await;
        }
        // the stream wrapper takes its hidden params over from the seed, so a key written on the ChatStream itself is lost
        CallOutcome::ChatStream(_) => port.update(Some(&mut hidden), update).await,
    }
    (outcome, hidden)
}
