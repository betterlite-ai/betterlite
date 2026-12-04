use betterlite_models::decisions::Json;
use betterlite_openai::api::responses_event_records::records::{
    KnownResponseEvent, ResponsesAPIStreamingResponse,
};
use serde_json::Number;

use crate::api::response_id_traversal::response_id::transcode;

use super::error::RoundError;

pub const RESPONSE_CREATED: &str = "response.created";
pub const RESPONSE_IN_PROGRESS: &str = "response.in_progress";
pub const RESPONSE_COMPLETED: &str = "response.completed";
pub const OUTPUT_ITEM_ADDED: &str = "response.output_item.added";

// A round's openers are dropped once a follow-up round streams onto the same public lifecycle.
#[must_use]
pub fn is_follow_up_opener(event: &ResponsesAPIStreamingResponse) -> bool {
    match event {
        ResponsesAPIStreamingResponse::Known(known) => matches!(
            known.as_ref(),
            KnownResponseEvent::ResponseCreated(_) | KnownResponseEvent::ResponseInProgress(_)
        ),
        ResponsesAPIStreamingResponse::Generic(generic) => matches!(
            generic.r#type.as_str(),
            RESPONSE_CREATED | RESPONSE_IN_PROGRESS
        ),
    }
}

// A completion is a completion only when the event's type is exactly response.completed.
#[must_use]
pub fn is_completed(event: &ResponsesAPIStreamingResponse) -> bool {
    match event {
        ResponsesAPIStreamingResponse::Known(known) => {
            matches!(known.as_ref(), KnownResponseEvent::ResponseCompleted(_))
        }
        ResponsesAPIStreamingResponse::Generic(generic) => {
            generic.r#type.as_str() == RESPONSE_COMPLETED
        }
    }
}

// The discovery phase starts right after the first response.output_item.added frame.
#[must_use]
pub fn is_output_item_added(event: &ResponsesAPIStreamingResponse) -> bool {
    match event {
        ResponsesAPIStreamingResponse::Known(known) => {
            matches!(known.as_ref(), KnownResponseEvent::OutputItemAdded(_))
        }
        ResponsesAPIStreamingResponse::Generic(generic) => {
            generic.r#type.as_str() == OUTPUT_ITEM_ADDED
        }
    }
}

// The event's integer output_index, exactly as Python's isinstance(value, int) sees it.
pub fn output_index(event: &ResponsesAPIStreamingResponse) -> Result<Option<i64>, RoundError> {
    let value: Json = transcode(event)?;
    let Json::Object(fields) = value else {
        return Ok(None);
    };
    match fields.get("output_index") {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Number(number)) => Ok(number.as_i64()),
        Some(Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_)) => Ok(None),
    }
}

// _set_event_field(chunk, "output_index", index + offset): only an integer index moves.
pub fn shift_output_index(
    event: &mut ResponsesAPIStreamingResponse,
    offset: i64,
) -> Result<(), RoundError> {
    let mut value: Json = transcode(event)?;
    let Json::Object(fields) = &mut value else {
        return Ok(());
    };
    if let Some(Json::Number(number)) = fields.get_mut("output_index") {
        if let Some(index) = number.as_i64() {
            *number = Number::from(index.saturating_add(offset));
        }
    }
    *event = transcode(&value)?;
    Ok(())
}
