use betterlite_db::budget_permission_rows::JsonData;
use betterlite_logging::python_json::dumps;
use betterlite_models::{
    decisions::Json, key_digest::hashing::hash_token, model_registration::JsonObject,
};
use betterlite_server_base::router_dependencies::config_write::validate_config_write;
use betterlite_server_management::member_router_writes::body::{object, text};

// The startup crate depends on this server, so share its normalization at source.
#[path = "../../../betterlite/src/startup_checks/tuning/tuning_payload.rs"]
mod tuning_payload;

pub(super) fn changed(config: &Json, id: &str, baseline: Option<&JsonData>) -> bool {
    let Some(JsonData::Object(recorded)) = baseline else {
        return false;
    };
    let empty = JsonObject::new();
    let fields = object(Some(config)).unwrap_or(&empty);
    if !matches!(
        text(fields.get("classifier_type")),
        None | Some("heuristic" | "heuristic_first" | "hybrid")
    ) {
        return false;
    }
    if validate_config_write(Some(config)).is_err() {
        return false;
    }
    let Some(payload) = tuning_payload::payload(fields) else {
        return false;
    };
    let original = if let Some(JsonData::String(value)) = recorded.get(&format!("db:{id}")) {
        value.clone()
    } else {
        hash_token("{}")
    };
    hash_token(&compact(&Json::Object(payload))) != original
}

// Python escapes non-ASCII and formats floats differently from serde_json. Only separators lose spaces.
fn compact(value: &Json) -> String {
    match value {
        Json::List(values) => format!(
            "[{}]",
            values.iter().map(compact).collect::<Vec<_>>().join(",")
        ),
        Json::Object(fields) => {
            let pairs = fields
                .iter()
                .map(|(key, item)| {
                    let name = dumps(&Json::Text(key.clone()));
                    format!("{name}:{}", compact(item))
                })
                .collect::<Vec<_>>();
            format!("{{{}}}", pairs.join(","))
        }
        Json::Bool(_) | Json::Text(_) | Json::Null | Json::Number(_) => dumps(value),
    }
}
