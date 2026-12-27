use indexmap::IndexMap;
use serde_json::{Map, Value};

// add_provider_specific_params_to_optional_params carries a param OpenAI does not name in extra_body; Fireworks reads its guided decoding there
pub const EXTRA_BODY_PARAMS: [&str; 3] = ["guided_choice", "guided_grammar", "guided_json"];

// a null param never reaches extra_body, and an empty one is left out because the SDK merges nothing from it
pub fn attach_extra_body(passthrough: &IndexMap<String, Value>, params: &mut Map<String, Value>) {
    let extra_body: Map<String, Value> = passthrough
        .iter()
        .filter(|(name, value)| EXTRA_BODY_PARAMS.contains(&name.as_str()) && !value.is_null())
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    if !extra_body.is_empty() {
        params.insert(String::from("extra_body"), Value::Object(extra_body));
    }
}
