use betterlite_models::decisions::Json;
use indexmap::IndexMap;

use super::hooks::JsonObject;

// The transcription handler's data: the routing model plus the original body minus its root model
pub(crate) fn data(body: &JsonObject, model: &str) -> JsonObject {
    let forwarded = body
        .iter()
        .filter(|(key, _value)| key.as_str() != "model")
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect::<JsonObject>();
    let mut data = IndexMap::new();
    data.insert(String::from("model"), Json::Text(model.to_owned()));
    data.insert(
        String::from("transcription_session"),
        Json::Object(forwarded),
    );
    data
}
