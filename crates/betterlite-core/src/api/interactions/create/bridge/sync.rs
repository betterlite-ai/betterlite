use super::{BridgeCall, iterator_setup};
use crate::api::responses_handler::dispatch::{
    HandlerRequest, InteractionsAnswer, interactions_api_handler,
};
use crate::api::responses_handler::error::InteractionsHandlerError;
use crate::api::responses_handler::operation::ResponsesOperation;
use crate::api::responses_handler::streams::SyncResponsesAnswer;
use crate::api::responses_handler::sync_iterator::InteractionsSyncIterator;
use crate::api::responses_transform::request::ResponsesRequest;
use secrecy::SecretString;
// the sync handler builds the Responses request from JSON extras, so the configured key joins it here as a SecretString
struct KeyedOperation<'call, Operation> {
    operation: &'call Operation,
    api_key: Option<&'call SecretString>,
}
impl<Operation> ResponsesOperation for KeyedOperation<'_, Operation>
where
    Operation: ResponsesOperation,
{
    type Context = Operation::Context;
    type Error = Operation::Error;
    fn responses(
        &self,
        request: &ResponsesRequest,
        context: Self::Context,
    ) -> Result<SyncResponsesAnswer<Self::Error>, Self::Error> {
        let mut keyed = request.clone();
        keyed.api_key = self.api_key.cloned();
        self.operation.responses(&keyed, context)
    }
}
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
    let keyed = KeyedOperation {
        operation,
        api_key: call.api_key,
    };
    interactions_api_handler::<Operation::Context, Operation::Error>(&keyed, &request, context)
}
