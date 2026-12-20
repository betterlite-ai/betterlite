use super::{BridgeCall, iterator_setup};
use crate::api::responses_handler::dispatch::{
    HandlerRequest, InteractionsAnswer, interactions_api_handler,
};
use crate::api::responses_handler::error::InteractionsHandlerError;
use crate::api::responses_handler::operation::ResponsesOperation;
use crate::api::responses_handler::sync_iterator::InteractionsSyncIterator;
pub(crate) fn call_sync<Operation>(
    operation: &Operation,
    context: Operation::Context,
    call: &BridgeCall<'_>,
) -> Result<
    InteractionsAnswer<InteractionsSyncIterator<Operation::Error>>,
    InteractionsHandlerError<Operation::Error>,
>
where
    Operation: ResponsesOperation,
{
    let setup = iterator_setup(call, Some(call.provider));
    let request = HandlerRequest {
        setup,
        stream: call.stream,
        extras: &call.extras,
        zone: call.zone,
    };
    interactions_api_handler::<Operation::Context, Operation::Error>(operation, &request, context)
}
