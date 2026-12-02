use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use super::{MODEL, SESSION};

// _with_router_resolved_session_model: the session map follows the deployment the router picked, only when it names a model.
pub(super) fn resolved_session_model(session: Option<&Json>, model_name: &str) -> JsonObject {
    let Some(Json::Object(fields)) = session else {
        return JsonObject::new();
    };
    if !fields.contains_key(MODEL) {
        return JsonObject::new();
    }
    let mut resolved = fields.clone();
    resolved.insert(String::from(MODEL), Json::Text(model_name.to_owned()));
    JsonObject::from([(String::from(SESSION), Json::Object(resolved))])
}
