use super::native::endpoint_params;
use super::params::litellm_metadata;
use super::prepare::Prepared;
use super::request::{InteractionCreateRequest, InteractionEndpoint};
use crate::api::api_boundaries::ApiLimits;
use crate::api::responses_handler::async_iterator::InteractionsAsyncIterator;
use crate::api::responses_handler::dispatch::{
    AsyncHandlerRequest, InteractionsAnswer, async_interactions_api_handler,
};
use crate::api::responses_handler::error::InteractionsHandlerError;
use crate::api::responses_handler::operation::AsyncResponsesOperation;
use crate::api::responses_handler::state::IteratorSetup;
use crate::api::responses_transform::request::to_responses_request;
use betterlite_anthropic::stream_state::state::IdSource;
use betterlite_http::interactions::base::Params;
use betterlite_models::controls::json_value::JsonValue;
use jiff::tz::TimeZone;
use secrecy::SecretString;
mod sync;
pub(crate) use self::sync::call_sync;
pub(crate) struct BridgeCall<'call> {
    pub(crate) model: &'call str,
    pub(crate) input_json: Option<&'call JsonValue>,
    pub(crate) optional_params: &'call Params,
    pub(crate) extras: Params,
    pub(crate) api_key: Option<&'call SecretString>,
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
        endpoint: &'call InteractionEndpoint,
        ids: &'call dyn IdSource,
        zone: &'call TimeZone,
        limits: ApiLimits,
    ) -> Self {
        Self {
            model: prepared.routed.model.as_deref().unwrap_or_default(),
            input_json: prepared.input_json.as_ref(),
            optional_params: &prepared.optional_params,
            extras: endpoint_params(&prepared.extras, endpoint),
            api_key: endpoint.api_key.as_ref(),
            provider: &prepared.routed.provider,
            stream: request.stream,
            metadata: litellm_metadata(&prepared.extras),
            ids,
            zone,
            limits,
        }
    }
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
    let mut responses_request =
        to_responses_request(call.model, call.input_json, call.optional_params, &extras)
            .map_err(InteractionsHandlerError::<Operation::Error>::Transform)?;
    responses_request.api_key = call.api_key.cloned();
    let setup = iterator_setup(call, None);
    let request = AsyncHandlerRequest {
        responses_request: &responses_request,
        setup,
        zone: call.zone,
    };
    async_interactions_api_handler(operation, &request, context).await
}
const fn iterator_setup<'call>(
    call: &'call BridgeCall<'call>,
    custom_llm_provider: Option<&'call str>,
) -> IteratorSetup<'call> {
    IteratorSetup {
        model: call.model,
        request_input: call.input_json,
        optional_params: call.optional_params,
        custom_llm_provider,
        litellm_metadata: &call.metadata,
        ids: call.ids,
        limits: call.limits,
    }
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
