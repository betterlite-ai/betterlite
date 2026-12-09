use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_management::list_api::plan::query::decode_list_query;

pub(super) const SEARCH_TOOL_NAME: &str = "search_tool_name";

// only a JSON object is a body this route edits; bad JSON, an empty body or another root is an unhandled error
#[must_use]
pub fn decode_body(body: &[u8]) -> Option<JsonObject> {
    match serde_json::from_slice::<Json>(body) {
        Ok(Json::Object(data)) => Some(data),
        Ok(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_))
        | Err(_) => None,
    }
}

// FastAPI binds search_tool_name as a query parameter on the two paths without a placeholder, and Starlette keeps the last value of a repeated name, a blank one included
#[must_use]
pub fn query_tool_name(query: &[u8]) -> Option<String> {
    let decoded = decode_list_query(query);
    let name = decoded.last_value.get(SEARCH_TOOL_NAME)?;
    Some(name.clone())
}
