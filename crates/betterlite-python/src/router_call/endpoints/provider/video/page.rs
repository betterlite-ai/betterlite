use super::{GenericError, Json, Kind, VideoReply, convert, internal};
use betterlite_openai::videos::list;
use betterlite_router::fallback_attempts::metadata::{MODEL_GROUP_KEY, request_metadata};
use betterlite_router::router_core::headers::{
    Response, apply_response_model_id, ensure_additional_headers, prepare_response,
    write_hidden_params,
};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;

// Capture the deployment before request construction consumes its metadata.
pub(super) fn route(kind: Kind, fields: &RequestMap) -> Option<RequestMap> {
    if kind != Kind::List {
        return None;
    }
    let Json::Object(info) = fields.get("model_info")? else {
        return None;
    };
    let model_info = RequestMap::from([("id".to_owned(), info.get("id")?.clone())]);
    let metadata = request_metadata(fields);
    let group = metadata
        .litellm_metadata
        .values
        .model_group
        .or(metadata.metadata.values.model_group);
    Some(RequestMap::from([
        ("model_info".to_owned(), Json::Object(model_info)),
        (
            MODEL_GROUP_KEY.to_owned(),
            group.map_or(Json::Null, Json::Text),
        ),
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
    if let Some(mut metadata) = route {
        let response = prepare_response(Response::Object(fields)).map(|mut prepared| {
            apply_response_model_id(&mut prepared, Some(&metadata));
            let group = metadata.shift_remove(MODEL_GROUP_KEY).unwrap_or(Json::Null);
            ensure_additional_headers(&mut prepared)
                .insert("x-litellm-model-group".to_owned(), group);
            write_hidden_params(prepared)
        });
        let Some(Response::Object(stamped)) = response else {
            return Err(GenericError::from(plain_error("expected a video page")));
        };
        fields = stamped;
    }
    Ok(VideoReply::Json(convert(&fields)?))
}
