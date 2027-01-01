use super::super::{
    Call, GigachatCall, Regional, RegionalPrepared, RegionalRequest, dispatch_error,
};
use super::{DispatchedInput, TEXT_COMPLETION_STREAM_ABSENT, dispatched, minimax_call, options};
use crate::operation::{ChatOperation, OperationError};
use crate::prepared::body::headers::CallerHeaders as _;
use crate::prepared::body::headers::supplied_error;
use crate::prepared::{PreparedRequest, body, deployment::Deployment};
use crate::regional_host_dispatch::logging::convert;
use betterlite_openai::openai_base_config::CatalogCapabilities;
use betterlite_prompts::message_content::Message;
use std::sync::Arc;

pub(super) fn gateway_chat(
    regional: Regional,
    operation: &ChatOperation,
    deployment: &Deployment,
    catalog: &CatalogCapabilities,
    stream: Option<bool>,
) -> Result<PreparedRequest, OperationError> {
    let mut fields = body::chat_request_fields(&operation.request)?;
    // the bridge's own marker names the route's stream, so it is not a provider parameter
    fields
        .params
        .retain(|name, _value| name != TEXT_COMPLETION_STREAM_ABSENT);
    let messages: Vec<Message> = convert(&operation.request.messages).map_err(dispatch_error)?;
    let optional = options(regional, &fields.params, deployment, catalog, stream)?;
    let named = stream.unwrap_or(false);
    let delayed = matches!(regional, Regional::Gigachat);
    let request_headers = operation.request.immediate_headers(delayed);
    let supplied = request_headers.map_err(supplied_error)?;
    let input = DispatchedInput {
        messages: &messages,
        optional: &optional,
        headers: supplied.as_ref(),
    };
    let mut call = dispatched(regional, &input, deployment, named)?;
    let prepared = if delayed {
        let attached = operation.request.text_headers.as_ref();
        let text_headers = attached
            .filter(|text| !text.merged.is_empty())
            .map(Arc::clone);
        if text_headers.is_some() {
            // Explicit caller headers take the place of the configured fallback.
            call.headers = None;
        }
        Call::Gigachat(Box::new(GigachatCall { text_headers, call }))
    } else {
        Call::Minimax(Box::new(minimax_call(
            &call,
            &fields.messages,
            deployment,
            operation.request.model.as_deref(),
        )?))
    };
    Ok(PreparedRequest::Regional(RegionalPrepared {
        call: prepared,
        request: RegionalRequest::Chat(Box::new(operation.request.clone())),
        stream: named,
    }))
}
