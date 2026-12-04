use betterlite_models::decisions::Json;
use betterlite_openai::api::responses_event_records::records::ResponsesAPIStreamingResponse;
use serde_json::Number;

use crate::api::response_id_traversal::response_id::transcode;

use super::error::RoundError;

fn field(event: &ResponsesAPIStreamingResponse, name: &str) -> Result<Option<Json>, RoundError> {
    let value: Json = transcode(event)?;
    let Json::Object(fields) = value else {
        return Ok(None);
    };
    Ok(fields.get(name).cloned())
}

// getattr(chunk, "type", None) == expected: the declared type only, nothing inferred.
pub fn has_type(event: &ResponsesAPIStreamingResponse, expected: &str) -> Result<bool, RoundError> {
    Ok(matches!(
        field(event, "type")?,
        Some(Json::Text(name)) if name == expected
    ))
}

// The event's integer output_index, exactly as Python's isinstance(value, int) sees it.
pub fn output_index(event: &ResponsesAPIStreamingResponse) -> Result<Option<i64>, RoundError> {
    match field(event, "output_index")? {
        Some(Json::Number(number)) => Ok(number.as_i64()),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_)) => {
            Ok(None)
        }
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
    if let Some(Json::Number(number)) = fields.get_mut("output_index")
        && let Some(index) = number.as_i64()
    {
        *number = Number::from(index.saturating_add(offset));
    }
    *event = transcode(&value)?;
    Ok(())
}
