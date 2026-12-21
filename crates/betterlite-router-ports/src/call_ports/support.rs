use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
pub(super) const RETRY_SKIPPED: &str = "__b8630_retry_skipped";
pub(super) fn text_of<'fields>(fields: &'fields JsonObject, key: &str) -> Option<&'fields str> {
    let Some(Json::Text(value)) = fields.get(key) else {
        return None;
    };
    Some(value)
}
pub(super) fn object_of(fields: &JsonObject, key: &str) -> JsonObject {
    let Some(Json::Object(value)) = fields.get(key) else {
        return JsonObject::new();
    };
    value.clone()
}
pub(super) fn list_of(fields: &JsonObject, key: &str) -> Vec<Json> {
    let Some(Json::List(value)) = fields.get(key) else {
        return Vec::new();
    };
    value.clone()
}
