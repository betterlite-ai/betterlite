use super::{GenericError, RequestMap, VideoReply, convert, internal};
use betterlite_openai::videos::list;

// The async SDK attaches routing metadata separately. Blocking pages keep the provider's fields.
pub(super) fn answer(body: &[u8], provider: &str) -> Result<VideoReply, GenericError> {
    let fields: RequestMap = serde_json::from_slice(body).map_err(internal)?;
    // The typed list would synthesize data: [] on a provider error envelope.
    if fields.contains_key("data") {
        let page = list::list_response(body, Some(provider)).map_err(internal)?;
        return Ok(VideoReply::Json(convert(&page)?));
    }
    Ok(VideoReply::Json(convert(&fields)?))
}
