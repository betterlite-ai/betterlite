use super::{GenericError, Json, Kind, RequestMap, VideoReply, convert, internal};
use betterlite_openai::videos::list;
use betterlite_router::fallback_attempts::metadata::request_metadata;

// Capture the selected deployment before request construction consumes the fields.
// The router's fallback walk adds the actual attempt counts to these headers.
pub(super) fn route(kind: Kind, fields: &RequestMap) -> Option<RequestMap> {
    if kind != Kind::List {
        return None;
    }
    let Json::Object(info) = fields.get("model_info")? else {
        return None;
    };
    let id = info.get("id")?.clone();
    let metadata = request_metadata(fields);
    let group = metadata
        .litellm_metadata
        .values
        .model_group
        .or(metadata.metadata.values.model_group);
    let headers = RequestMap::from([(
        "x-litellm-model-group".to_owned(),
        group.map_or(Json::Null, Json::Text),
    )]);
    Some(RequestMap::from([
        ("model_id".to_owned(), id),
        ("additional_headers".to_owned(), Json::Object(headers)),
    ]))
}

pub(super) fn answer(
    body: &[u8],
    provider: &str,
    route: Option<RequestMap>,
) -> Result<VideoReply, GenericError> {
    let mut fields: RequestMap = serde_json::from_slice(body).map_err(internal)?;
    // The typed list would synthesize data: [] on a provider error envelope.
    if fields.contains_key("data") {
        let page = list::list_response(body, Some(provider)).map_err(internal)?;
        fields = convert(&page)?;
    }
    if let Some(hidden) = route {
        fields.insert("_hidden_params".to_owned(), Json::Object(hidden));
    }
    Ok(VideoReply::Json(convert(&fields)?))
}
