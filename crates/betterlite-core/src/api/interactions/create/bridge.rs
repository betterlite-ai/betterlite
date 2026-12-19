use super::params::litellm_metadata;
use super::prepare::Prepared;
use super::request::InteractionCreateRequest;
use crate::api::api_boundaries::ApiLimits;
use crate::api::responses_handler::async_iterator::InteractionsAsyncIterator;
use crate::api::responses_handler::dispatch::{
    AsyncHandlerRequest, HandlerRequest, InteractionsAnswer, async_interactions_api_handler,
    interactions_api_handler,
};
use crate::api::responses_handler::error::InteractionsHandlerError;
use crate::api::responses_handler::operation::{AsyncResponsesOperation, ResponsesOperation};
use crate::api::responses_handler::state::IteratorSetup;
use crate::api::responses_handler::sync_iterator::InteractionsSyncIterator;
use crate::api::responses_transform::request::to_responses_request;
use betterlite_anthropic::stream_state::state::IdSource;
use betterlite_http::interactions::base::Params;
use betterlite_models::controls::json_value::JsonValue;
use jiff::tz::TimeZone;
pub(crate) struct BridgeCall<'call> {
    pub(crate) model: &'call str,
    pub(crate) input_json: Option<&'call JsonValue>,
    pub(crate) optional_params: &'call Params,
    pub(crate) extras: &'call Params,
    pub(crate) provider: &'call str,
    pub(crate) stream: Option<bool>,
    pub(crate) metadata: Params,
    pub(crate) ids: &'call dyn IdSource,
    pub(crate) zone: &'call TimeZone,
    pub(crate) limits: ApiLimits,
}
impl<'call> BridgeCall<'call> {
    pub(crate) fn new(
        prepared: &'call Prepared,
        request: &'call InteractionCreateRequest<'_>,
        ids: &'call dyn IdSource,
        zone: &'call TimeZone,
        limits: ApiLimits,
    ) -> Self {
        Self {
            model: prepared.routed.model.as_deref().unwrap_or_default(),
            input_json: prepared.input_json.as_ref(),
            optional_params: &prepared.optional_params,
            extras: &prepared.failure.extra_kwargs,
            provider: &prepared.routed.provider,
            stream: request.stream,
            metadata: litellm_metadata(&prepared.stripped_kwargs),
            ids,
            zone,
            limits,
        }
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
    let setup = IteratorSetup {
        model: call.model,
        request_input: call.input_json,
        optional_params: call.optional_params,
        custom_llm_provider: Some(call.provider),
        litellm_metadata: &call.metadata,
        ids: call.ids,
        limits: call.limits,
    };
    let request = HandlerRequest {
        setup,
        stream: call.stream,
        extras: call.extras,
        zone: call.zone,
    };
    let handler: &dyn ResponsesOperation<Context = Operation::Context, Error = Operation::Error> =
        operation;
    interactions_api_handler::<Operation::Context, Operation::Error>(handler, &request, context)
}
pub(crate) async fn call_async<Operation>(
    operation: &Operation,
    context: Operation::Context,
    call: &BridgeCall<'_>,
) -> Result<
    InteractionsAnswer<InteractionsAsyncIterator<Operation::Error>>,
    InteractionsHandlerError<Operation::Error>,
>
where
    Operation: AsyncResponsesOperation,
{
    let extras = async_extras(call);
    let responses_request =
        to_responses_request(call.model, call.input_json, call.optional_params, &extras)
            .map_err(InteractionsHandlerError::Transform)?;
    let setup = IteratorSetup {
        model: call.model,
        request_input: call.input_json,
        optional_params: call.optional_params,
        custom_llm_provider: None,
        litellm_metadata: &call.metadata,
        ids: call.ids,
        limits: call.limits,
    };
    let request = AsyncHandlerRequest {
        responses_request: &responses_request,
        setup,
        zone: call.zone,
    };
    async_interactions_api_handler(operation, &request, context).await
}
fn async_extras(call: &BridgeCall<'_>) -> Params {
    let mut extras = call.extras.clone();
    extras.insert(
        "stream".to_owned(),
        call.stream.map_or(JsonValue::Null, JsonValue::Bool),
    );
    extras.insert(
        "custom_llm_provider".to_owned(),
        JsonValue::Text(call.provider.to_owned()),
    );
    extras
}
