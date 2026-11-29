use std::collections::BTreeMap;

use betterlite_openai::api::responses_event_records::event_types::ResponseEvent;
use betterlite_openai::api::responses_event_records::records::{
    KnownResponseEvent, ResponsesAPIStreamingResponse,
};
use betterlite_openai::api::responses_objects::ResponseApiUsage;

use crate::chat_stream_fallback::usage::UsageError;

use super::adoption::StreamItem;

// Router._combine_responses_fallback_usage: only a terminal event whose response reports usage takes the partial counts.
pub(super) fn combine_into_item(
    item: &mut StreamItem,
    partial: &ResponseApiUsage,
) -> Result<(), UsageError> {
    let ResponsesAPIStreamingResponse::Known(known) = &mut item.event else {
        return Ok(());
    };
    let (KnownResponseEvent::ResponseCompleted(ResponseEvent { response, .. })
    | KnownResponseEvent::ResponseIncomplete(ResponseEvent { response, .. })
    | KnownResponseEvent::ResponseFailed(ResponseEvent { response, .. })) = known.as_mut()
    else {
        return Ok(());
    };
    let Some(fallback) = response.usage.as_ref() else {
        return Ok(());
    };
    let combined = combine(fallback, partial)?;
    response.usage = Some(combined);
    Ok(())
}

// The fresh three-count usage LiteLLM builds: the fallback's details and cost are dropped.
fn combine(
    fallback: &ResponseApiUsage,
    partial: &ResponseApiUsage,
) -> Result<ResponseApiUsage, UsageError> {
    Ok(ResponseApiUsage {
        input_tokens: sum(fallback.input_tokens, partial.input_tokens, "input_tokens")?,
        input_tokens_details: None,
        output_tokens: sum(
            fallback.output_tokens,
            partial.output_tokens,
            "output_tokens",
        )?,
        output_tokens_details: None,
        total_tokens: sum(fallback.total_tokens, partial.total_tokens, "total_tokens")?,
        cost: None,
        extra: BTreeMap::new(),
    })
}

fn sum(fallback: i64, partial: i64, field: &str) -> Result<i64, UsageError> {
    fallback
        .checked_add(partial)
        .ok_or_else(|| UsageError::Overflow {
            field: field.to_owned(),
        })
}
